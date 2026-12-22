#![cfg(feature = "zcash")]

mod setup;
use setup::*;

use bitcoin::{Amount, TxOut};
use satoshi_bridge::network::{Address, Chain};

/// A Bonsai (post-quantum) spend only exists in v7 transactions, so this epoch
/// must be NU8: ZcashTestnet activates it at 4_726_000 (ZIP-0280).
const POST_NU8_HEIGHT: u32 = 4_750_000;

const BLOCK_HASH: &str = "0000192b58c1243a6fc53a41732593296ceee18de4923a0c354697acbad04b6d";
const ZEC_TADDR: &str = "tmD67UTsZ4iBbhCae4D43k1x8fhFNhwd4Jn";
const DEPOSIT_AMOUNT: u64 = 500_000;

/// A testnet Unified Address with a single post-quantum (Bonsai) receiver.
fn bonsai_address() -> String {
    use zcash_address::unified::{
        self, Encoding, PqP2shReceiver, PqScheme, Receiver, Revision, Uitem,
    };
    use zcash_address::{ToAddress, ZcashAddress};

    let receiver = PqP2shReceiver::from_parts(PqScheme::BONSAI, [0x5a; 32]);
    let ua = unified::Address::try_from_items(
        Revision::R2,
        vec![Uitem::Data(Receiver::PqP2sh(receiver))],
    )
    .unwrap();
    ZcashAddress::from_unified(zcash_protocol::consensus::NetworkType::Test, ua).encode()
}

/// ZIP 316's Bech32m variant: Bech32m without BIP 350's 90-character limit.
enum Bech32mZip316 {}
impl bitcoin::bech32::Checksum for Bech32mZip316 {
    type MidstateRepr = <bitcoin::bech32::Bech32m as bitcoin::bech32::Checksum>::MidstateRepr;
    const CODE_LENGTH: usize = 4194368;
    const CHECKSUM_LENGTH: usize = bitcoin::bech32::Bech32m::CHECKSUM_LENGTH;
    const GENERATOR_SH: [u32; 5] = bitcoin::bech32::Bech32m::GENERATOR_SH;
    const TARGET_RESIDUE: u32 = bitcoin::bech32::Bech32m::TARGET_RESIDUE;
}

/// The HRP padding ZIP 316 appends before F4Jumble.
fn ua_padding(hrp: &bitcoin::bech32::Hrp) -> [u8; 16] {
    let mut padding = [0u8; 16];
    padding[..hrp.len()].copy_from_slice(hrp.as_str().as_bytes());
    padding
}

/// Decodes a Unified Address to its HRP and raw typed items, following ZIP 316
/// directly: Bech32m, F4Jumble inverse, then the HRP padding removed. Nothing
/// here applies `zcash_address`'s rules about which receivers may combine.
fn ua_to_raw_items(address: &str) -> (bitcoin::bech32::Hrp, Vec<u8>) {
    let parsed =
        bitcoin::bech32::primitives::decode::CheckedHrpstring::new::<Bech32mZip316>(address)
            .unwrap();
    let hrp = parsed.hrp();
    let mut bytes: Vec<u8> = parsed.byte_iter().collect();
    f4jumble::f4jumble_inv_mut(&mut bytes).unwrap();
    let (items, padding) = bytes.split_at(bytes.len() - 16);
    assert_eq!(padding, ua_padding(&hrp));
    (hrp, items.to_vec())
}

/// The inverse of [`ua_to_raw_items`]: encodes raw typed items as a Unified
/// Address without checking which receivers they hold.
fn ua_from_raw_items(hrp: bitcoin::bech32::Hrp, items: &[u8]) -> String {
    let mut padded = items.to_vec();
    padded.extend_from_slice(&ua_padding(&hrp));
    let jumbled = f4jumble::f4jumble(&padded).unwrap();
    bitcoin::bech32::encode::<Bech32mZip316>(hrp, &jumbled).unwrap()
}

/// Inserts a typed item right before the PQ P2SH item (typecode 0x04), where
/// ZIP 316's ascending typecode order puts any receiver with a lower typecode.
fn insert_before_pq_item(items: &[u8], typecode: u8, data: &[u8]) -> Vec<u8> {
    let mut i = 0;
    while i < items.len() {
        let (item_typecode, len) = (items[i], items[i + 1]);
        // Single-byte CompactSize typecodes and lengths, as in these addresses.
        assert!(item_typecode < 0xfd && len < 0xfd);
        if item_typecode == 0x04 {
            let mut out = items[..i].to_vec();
            out.push(typecode);
            out.push(u8::try_from(data.len()).unwrap());
            out.extend_from_slice(data);
            out.extend_from_slice(&items[i..]);
            return out;
        }
        i += 2 + usize::from(len);
    }
    panic!("no PQ P2SH item");
}

/// A Bonsai Unified Address with one more receiver of `typecode`, encoded
/// byte for byte so that `zcash_address`'s builder cannot refuse it.
fn bonsai_address_with(typecode: u8, data: &[u8]) -> String {
    let (hrp, items) = ua_to_raw_items(&bonsai_address());
    ua_from_raw_items(hrp, &insert_before_pq_item(&items, typecode, data))
}

const NOT_PERMITTED_BESIDE_PQ: &str = "is not permitted beside a post-quantum P2SH item";

/// Review question: if a Unified Address held both a transparent and a Bonsai
/// receiver, `target_script_pubkey` would pick the transparent script, and a
/// withdrawal paying the Bonsai receiver would fail. Such an address cannot
/// reach the bridge: ZIP 316 forbids a PQ receiver next to a P2PKH, P2SH or
/// Sapling receiver, and the parser the bridge uses enforces it.
#[test]
fn test_address_cannot_hold_transparent_and_bonsai_receivers() {
    let bonsai = bonsai_address();

    // Control: the hand encoder reproduces a valid address exactly.
    let (hrp, items) = ua_to_raw_items(&bonsai);
    assert_eq!(ua_from_raw_items(hrp, &items), bonsai);

    // Control: Orchard may sit next to a Bonsai receiver, so the same insertion
    // yields an address the bridge accepts, with the same Bonsai script.
    let with_orchard = Address::parse(&bonsai_address_with(0x03, &[0x22; 43]), Chain::ZcashTestnet)
        .expect("Orchard is permitted beside a PQ receiver");
    assert_eq!(
        with_orchard.pq_output_script(),
        Address::parse(&bonsai, Chain::ZcashTestnet)
            .unwrap()
            .pq_output_script()
    );

    // P2PKH (0x00) and P2SH (0x01) next to a Bonsai receiver never parse, so
    // `target_script_pubkey` never sees an address with both scripts.
    for (typecode, name) in [(0x00, "P2PKH"), (0x01, "P2SH")] {
        let mixed = bonsai_address_with(typecode, &[0x33; 20]);
        let err = Address::parse(&mixed, Chain::ZcashTestnet)
            .expect_err(&format!("{name} beside a PQ receiver must be rejected"));
        assert!(
            err.contains(&format!(
                "Typecode 0x{typecode:02X} {NOT_PERMITTED_BESIDE_PQ}"
            )),
            "{name}: {err}"
        );
    }
}

/// Deposits `DEPOSIT_AMOUNT` for alice from a Bonsai address (a v7 deposit)
/// and returns its txid.
async fn deposit_from_bonsai(context: &Context) -> String {
    let deposit_msg = DepositMsg {
        recipient_id: context.get_account_by_name("alice").sdk_id(),
        post_actions: None,
        extra_msg: None,
        safe_deposit: Some(satoshi_bridge::SafeDepositMsg { msg: String::new() }),
        refund_address: None,
    };
    let deposit_address = context
        .get_user_deposit_address(deposit_msg.clone())
        .await
        .unwrap();
    let tx_bytes = setup::utils::generate_v7_pq_deposit_tx_bytes(&deposit_address, DEPOSIT_AMOUNT);
    let txid = satoshi_bridge::WrappedTransaction::decode(&tx_bytes, &Chain::ZcashTestnet)
        .unwrap()
        .compute_txid()
        .to_string();
    check!(context.verify_deposit_v2(
        "relayer",
        deposit_msg,
        tx_bytes,
        0,
        proof_json(BLOCK_HASH.to_string(), 1, vec![])
    ));
    txid
}

/// A user funds the bridge's ordinary deposit address from a Bonsai address.
/// The deposit arrives as a v7 transaction with Bonsai inputs; the full-proof
/// path must credit it under its v7 txid, and the bridge must be able to
/// spend the resulting legacy UTXO in a regular v6 withdrawal.
#[tokio::test]
async fn test_deposit_from_bonsai_address_and_spend_it() {
    let worker = near_workspaces::sandbox().await.unwrap();
    let context = Context::new(&worker, Some("ZcashTestnet".to_string())).await;
    check!(context.storage_deposit("nbtc", "alice"));
    check!(context.set_withdraw_bridge_fee(20000, 0, 9000));
    let config = context.get_bridge_config().await.unwrap();
    context.set_light_client_block_height(POST_NU8_HEIGHT).await;

    let deposit_msg = DepositMsg {
        recipient_id: context.get_account_by_name("alice").sdk_id(),
        post_actions: None,
        extra_msg: None,
        safe_deposit: Some(satoshi_bridge::SafeDepositMsg { msg: String::new() }),
        refund_address: None,
    };
    let deposit_address = context
        .get_user_deposit_address(deposit_msg.clone())
        .await
        .unwrap();
    let tx_bytes = setup::utils::generate_v7_pq_deposit_tx_bytes(&deposit_address, DEPOSIT_AMOUNT);

    let tx = satoshi_bridge::WrappedTransaction::decode(&tx_bytes, &Chain::ZcashTestnet).unwrap();
    assert_eq!(
        tx.inner_tx.version(),
        zcash_primitives::transaction::TxVersion::V7
    );
    assert!(!tx
        .inner_tx
        .transparent_bundle()
        .unwrap()
        .pq_inputs()
        .is_empty());
    let txid = tx.compute_txid().to_string();

    check!(context.verify_deposit_v2(
        "relayer",
        deposit_msg,
        tx_bytes,
        0,
        proof_json(BLOCK_HASH.to_string(), 1, vec![])
    ));

    let utxos = context.get_utxos_paged().await.unwrap();
    let utxo_key = format!("{txid}@0");
    assert!(
        utxos.contains_key(&utxo_key),
        "UTXO must be stored under the v7 txid, got {:?}",
        utxos.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        context.ft_balance_of("alice").await.unwrap().0,
        u128::from(DEPOSIT_AMOUNT),
        "a safe deposit mints the full amount"
    );

    // Spend the Bonsai-funded UTXO: an ordinary v6 withdrawal under NU8.
    let withdraw_amount = 200_000u128;
    let btc_gas_fee = 10_000u128;
    let withdraw_fee = config.withdraw_bridge_fee.get_fee(withdraw_amount);
    let recipient_amount = withdraw_amount - withdraw_fee - btc_gas_fee;
    let change_amount = u128::from(DEPOSIT_AMOUNT) - recipient_amount - btc_gas_fee;
    let script_pubkey = |address: &str| {
        Address::parse(address, Chain::ZcashTestnet)
            .unwrap()
            .script_pubkey()
            .unwrap()
    };
    let change_address = context.get_change_address().await.unwrap();

    check!(context.do_withdraw(
        "alice",
        "bridge",
        withdraw_amount,
        TokenReceiverMessage::Withdraw {
            target_btc_address: ZEC_TADDR.to_string(),
            input: vec![OutPoint {
                txid: txid.parse().unwrap(),
                vout: 0,
            }],
            output: vec![
                TxOut {
                    value: Amount::from_sat(recipient_amount as u64),
                    script_pubkey: script_pubkey(ZEC_TADDR),
                },
                TxOut {
                    value: Amount::from_sat(change_amount as u64),
                    script_pubkey: script_pubkey(&change_address),
                },
            ],
            max_gas_fee: None,
            chain_specific_data: None,
        }
    ));

    let pending_infos = context.get_btc_pending_infos_paged().await.unwrap();
    assert_eq!(pending_infos.len(), 1);
    let pending_id = pending_infos.keys().next().unwrap().clone();
    pending_infos[&pending_id].assert_pending_sign();

    check!(context.sign_btc_transaction("alice", &pending_id, 0, 0));
    let pending_infos = context.get_btc_pending_infos_paged().await.unwrap();
    pending_infos[&pending_id].assert_pending_verify();
}

/// A withdrawal to a Bonsai address: the recipient is named by its PQ output
/// script, the bridge builds a v7 transaction with a PQ output, its legacy
/// input is still signed with ECDSA (Chain Signatures), and verification
/// records the legacy change output as a new UTXO.
#[tokio::test]
async fn test_withdraw_to_bonsai_address() {
    let worker = near_workspaces::sandbox().await.unwrap();
    let context = Context::new(&worker, Some("ZcashTestnet".to_string())).await;
    check!(context.storage_deposit("nbtc", "alice"));
    check!(context.set_withdraw_bridge_fee(20000, 0, 9000));
    let config = context.get_bridge_config().await.unwrap();
    context.set_light_client_block_height(POST_NU8_HEIGHT).await;

    let deposit_txid = deposit_from_bonsai(&context).await;

    let recipient = bonsai_address();
    let recipient_script = Address::parse(&recipient, Chain::ZcashTestnet)
        .unwrap()
        .pq_output_script()
        .expect("Bonsai receiver");
    let change_script = Address::parse(
        &context.get_change_address().await.unwrap(),
        Chain::ZcashTestnet,
    )
    .unwrap()
    .script_pubkey()
    .unwrap();

    let withdraw_amount = 200_000u128;
    // A PQ output is larger than a P2PKH output, so ZIP 317 charges one more
    // logical action than for a transparent withdrawal.
    let btc_gas_fee = 15_000u128;
    let withdraw_fee = config.withdraw_bridge_fee.get_fee(withdraw_amount);
    let recipient_amount = withdraw_amount - withdraw_fee - btc_gas_fee;
    let change_amount = u128::from(DEPOSIT_AMOUNT) - recipient_amount - btc_gas_fee;

    check!(context.do_withdraw(
        "alice",
        "bridge",
        withdraw_amount,
        TokenReceiverMessage::Withdraw {
            target_btc_address: recipient,
            input: vec![OutPoint {
                txid: deposit_txid.parse().unwrap(),
                vout: 0,
            }],
            output: vec![
                TxOut {
                    value: Amount::from_sat(recipient_amount as u64),
                    script_pubkey: recipient_script.clone(),
                },
                TxOut {
                    value: Amount::from_sat(change_amount as u64),
                    script_pubkey: change_script.clone(),
                },
            ],
            max_gas_fee: None,
            chain_specific_data: None,
        }
    ));

    let pending_id = context
        .get_btc_pending_infos_paged()
        .await
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    check!(context.sign_btc_transaction("alice", &pending_id, 0, 0));

    let info = context.get_btc_pending_infos_paged().await.unwrap()[&pending_id].clone();
    info.assert_pending_verify();
    let signed = satoshi_bridge::WrappedTransaction::decode(
        info.tx_bytes_with_sign.as_ref().unwrap(),
        &Chain::ZcashTestnet,
    )
    .unwrap();
    assert_eq!(
        signed.inner_tx.version(),
        zcash_primitives::transaction::TxVersion::V7
    );
    assert_eq!(signed.compute_txid().to_string(), pending_id);
    let bundle = signed.inner_tx.transparent_bundle().unwrap();
    assert_eq!(bundle.pq_outputs().len(), 1);
    assert_eq!(
        bundle.pq_outputs()[0].value().into_u64(),
        recipient_amount as u64
    );
    assert_eq!(bundle.vout().len(), 1);
    assert_eq!(
        bundle.vout()[0].script_pubkey().0 .0,
        change_script.to_bytes()
    );

    check!(context.verify_withdraw_v2(
        "relayer",
        &pending_id,
        proof_json(BLOCK_HASH.to_string(), 1, vec![])
    ));
    assert!(context
        .get_btc_pending_infos_paged()
        .await
        .unwrap()
        .is_empty());
    let utxos = context.get_utxos_paged().await.unwrap();
    assert!(
        utxos.contains_key(&format!("{pending_id}@0")),
        "the legacy change output is the new UTXO, got {:?}",
        utxos.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        context.ft_balance_of("alice").await.unwrap().0,
        u128::from(DEPOSIT_AMOUNT) - withdraw_amount
    );
}

/// The same address as a withdrawal target: the withdrawal names the Bonsai
/// receiver, the contract rejects the address itself, and alice gets her nBTC
/// back with the bridge state unchanged.
#[tokio::test]
async fn test_withdraw_to_transparent_and_bonsai_address_is_rejected() {
    let worker = near_workspaces::sandbox().await.unwrap();
    let context = Context::new(&worker, Some("ZcashTestnet".to_string())).await;
    check!(context.storage_deposit("nbtc", "alice"));
    context.set_light_client_block_height(POST_NU8_HEIGHT).await;
    let deposit_txid = deposit_from_bonsai(&context).await;

    let utxos_before = context.get_utxos_paged().await.unwrap();
    let mixed = bonsai_address_with(0x00, &[0x33; 20]);
    let bonsai_script = Address::parse(&bonsai_address(), Chain::ZcashTestnet)
        .unwrap()
        .pq_output_script()
        .unwrap();
    let change_script = Address::parse(
        &context.get_change_address().await.unwrap(),
        Chain::ZcashTestnet,
    )
    .unwrap()
    .script_pubkey()
    .unwrap();

    let outcome = context
        .do_withdraw(
            "alice",
            "bridge",
            200_000,
            TokenReceiverMessage::Withdraw {
                target_btc_address: mixed,
                input: vec![OutPoint {
                    txid: deposit_txid.parse().unwrap(),
                    vout: 0,
                }],
                output: vec![
                    TxOut {
                        value: Amount::from_sat(150_000),
                        script_pubkey: bonsai_script,
                    },
                    TxOut {
                        value: Amount::from_sat(300_000),
                        script_pubkey: change_script,
                    },
                ],
                max_gas_fee: None,
                chain_specific_data: None,
            },
        )
        .await
        .unwrap();

    let failures = outcome
        .receipt_failures()
        .iter()
        .map(|f| format!("{f:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        failures.contains(NOT_PERMITTED_BESIDE_PQ),
        "expected the address to be rejected, got: {failures}"
    );
    assert_eq!(
        context.ft_balance_of("alice").await.unwrap().0,
        u128::from(DEPOSIT_AMOUNT),
        "the withdrawn nBTC is refunded"
    );
    assert!(context
        .get_btc_pending_infos_paged()
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        context
            .get_utxos_paged()
            .await
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        utxos_before.keys().collect::<Vec<_>>()
    );
}
