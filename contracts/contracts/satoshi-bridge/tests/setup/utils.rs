#![allow(dead_code)]
use std::str::FromStr;

use bitcoin::{
    absolute::LockTime, consensus::serialize, psbt::Input, transaction::Version, Address, Amount,
    Psbt, Transaction as BtcTransaction, TxIn, TxOut,
};
use near_workspaces::{result::ExecutionFinalResult, Result};
use satoshi_bridge::network::Chain;

pub const PRICE_ORICE_BTC_PRICE_ID: &str = "btc_price_id";
pub const PRICE_ORICE_NEAR_PRICE_ID: &str = "near_price_id";

pub const PYTH_ORICE_BTC_PRICE_ID: &str =
    "f9c0172ba10dfa4d19088d94f5bf61d3b54d5bd7483a322a982e1373ee8ea31b";
pub const PYTH_ORICE_NEAR_PRICE_ID: &str =
    "27e867f0f4f61076456d1a73b14c7edc1cf5cef4f4d6193a33424288f11bd0f4";

pub fn generate_psbt_hex(tx_ins: Vec<(&str, u32, u64, &str)>, tx_outs: Vec<(&str, u64)>) -> String {
    let psbt = Psbt {
        unsigned_tx: BtcTransaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: tx_ins
                .iter()
                .map(|(tx_id, vout, ..)| {
                    let mut tx_in = TxIn::default();
                    tx_in.previous_output.txid = tx_id.parse().unwrap();
                    tx_in.previous_output.vout = *vout;
                    tx_in.sequence.0 = 4294967293;
                    tx_in
                })
                .collect(),
            output: tx_outs
                .iter()
                .map(|(script_addr, value)| {
                    let address = Address::from_str(script_addr)
                        .expect("Invalid btc address")
                        .assume_checked();
                    TxOut {
                        value: Amount::from_sat(*value),
                        script_pubkey: address.script_pubkey(),
                    }
                })
                .collect(),
        },
        inputs: tx_ins
            .into_iter()
            .map(|(_tx_id, _vout, amount, script_addr)| {
                let address = Address::from_str(script_addr)
                    .expect("Invalid btc address")
                    .assume_checked();
                Input {
                    witness_utxo: Some(TxOut {
                        value: Amount::from_sat(amount),
                        script_pubkey: address.script_pubkey(),
                    }),
                    ..Default::default()
                }
            })
            .collect(),
        outputs: tx_outs.iter().map(|_| Default::default()).collect(),
        version: 0,
        xpub: Default::default(),
        proprietary: Default::default(),
        unknown: Default::default(),
    };
    psbt.serialize_hex()
}

pub fn generate_tx_in(tx_id: &str, vout: u32, script_addr: Option<&str>) -> TxIn {
    let mut tx_in = TxIn::default();
    tx_in.previous_output.txid = tx_id.parse().unwrap();
    tx_in.previous_output.vout = vout;
    tx_in.sequence.0 = 4294967293;
    if let Some(script_addr) = script_addr {
        let address = Address::from_str(script_addr)
            .expect("Invalid btc address")
            .assume_checked();
        tx_in.script_sig = address.script_pubkey();
    }
    tx_in
}

pub fn generate_tx_out(value: u64, script_addr: &str, chain: Chain) -> TxOut {
    let address =
        satoshi_bridge::network::Address::parse(script_addr, chain).expect("Invalid btc address");
    TxOut {
        value: Amount::from_sat(value),
        script_pubkey: address
            .script_pubkey()
            .expect("Failed to get script pubkey"),
    }
}
#[cfg(not(feature = "zcash"))]
pub fn generate_transaction_bytes(
    tx_ins: Vec<(&str, u32, Option<&str>)>,
    tx_outs: Vec<(&str, u64)>,
) -> Vec<u8> {
    serialize(&BtcTransaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: tx_ins
            .into_iter()
            .map(|(tx_id, vout, script_addr)| generate_tx_in(tx_id, vout, script_addr))
            .collect(),
        output: tx_outs
            .into_iter()
            .map(|(script_addr, value)| generate_tx_out(value, script_addr, Chain::BitcoinMainnet))
            .collect(),
    })
}

pub fn generate_input_bytes(
    tx_ins: Vec<(&str, u32, Option<&str>)>,
    tx_outs: Vec<(&str, u64)>,
) -> Vec<u8> {
    let mut bytes = generate_transaction_bytes(tx_ins, tx_outs);
    let mut sign_type = vec![1, 0, 0, 0];
    bytes.append(&mut sign_type);
    bytes
}

#[cfg(feature = "zcash")]
pub fn generate_transaction_bytes(
    tx_ins: Vec<(&str, u32, Option<&str>)>,
    tx_outs: Vec<(&str, u64)>,
) -> Vec<u8> {
    use zcash_primitives::transaction::{TransactionData, TxVersion};
    use zcash_protocol::consensus::{BlockHeight, BranchId};
    use zcash_script::script::Code;
    use zcash_transparent::bundle::{
        Authorized, OutPoint as ZcashOutPoint, TxIn as ZcashTxIn, TxOut as ZcashTxOut,
    };

    // Create transparent inputs
    let zcash_inputs: Vec<ZcashTxIn<Authorized>> = tx_ins
        .into_iter()
        .map(|(tx_id, vout, script_addr)| {
            // Parse the txid string to bytes
            let txid_bytes = hex::decode(tx_id).expect("Invalid txid hex");
            let mut txid_array = [0u8; 32];
            txid_array.copy_from_slice(&txid_bytes);

            let prevout = ZcashOutPoint::new(txid_array, vout);

            // Create script_sig from address if provided
            let script_sig = if let Some(addr) = script_addr {
                let address = Address::from_str(addr)
                    .expect("Invalid btc address")
                    .assume_checked();
                zcash_transparent::address::Script(Code(address.script_pubkey().to_bytes()))
            } else {
                zcash_transparent::address::Script(Code(vec![]))
            };

            ZcashTxIn::from_parts(prevout, script_sig, 4294967293) // sequence same as Bitcoin version
        })
        .collect();

    // Create transparent outputs
    let zcash_outputs: Vec<ZcashTxOut<zcash_protocol::value::Zatoshis>> = tx_outs
        .into_iter()
        .map(|(script_addr, value)| {
            // Try to parse as Zcash address first, fallback to Bitcoin address
            let script_pubkey = if script_addr.starts_with('t') || script_addr.starts_with('z') {
                // Zcash address, decoded by the contract's own parser
                let address =
                    satoshi_bridge::network::Address::parse(script_addr, Chain::ZcashMainnet)
                        .or_else(|_| {
                            satoshi_bridge::network::Address::parse(
                                script_addr,
                                Chain::ZcashTestnet,
                            )
                        })
                        .unwrap_or_else(|e| panic!("Invalid Zcash address {script_addr}: {e}"));
                let script_pubkey = address
                    .script_pubkey()
                    .expect("Zcash address has no transparent receiver");
                zcash_transparent::address::Script(Code(script_pubkey.to_bytes()))
            } else {
                // Bitcoin address
                let address = Address::from_str(script_addr)
                    .expect("Invalid btc address")
                    .assume_checked();
                zcash_transparent::address::Script(Code(address.script_pubkey().to_bytes()))
            };

            ZcashTxOut::new(
                zcash_protocol::value::Zatoshis::const_from_u64(value),
                script_pubkey,
            )
        })
        .collect();

    // Create transparent bundle
    let transparent_bundle = zcash_transparent::bundle::Bundle::from_legacy_parts(
        zcash_inputs,
        zcash_outputs,
        Authorized,
    );

    // Build Zcash v5 transaction
    // Use Nu6_1 for testnet to match contract's decode expectations
    let tx_data = TransactionData::from_parts(
        TxVersion::V5,               // V5
        BranchId::Nu6_1,             // Use Nu6_1 for testnet
        0,                           // lock_time
        BlockHeight::from_u32(2000), // expiry_height (must be > 0 for v5)
        Some(transparent_bundle),
        None, // sapling
        None, // orchard_v5
        None, // orchard (will be added later in withdrawal flow)
    )
    .expect("Invalid transaction value balance");

    // Freeze the transaction to get the final Transaction object
    let tx = tx_data.freeze().expect("Failed to freeze transaction");

    // Serialize the transaction
    let mut buf = Vec::new();
    tx.write(&mut buf)
        .expect("Failed to serialize Zcash transaction");

    buf
}

/// A v7 (ZIP 248) transaction paying `amount` to `deposit_address`, as a user
/// spending from a post-quantum (Bonsai) address would send it. It keeps the
/// inputs of the reference `MIXED` vector, one legacy and two Bonsai spends,
/// and its Bonsai outputs, and replaces the legacy outputs with the deposit.
///
/// The v7 txid commits to the transparent value balance, not to each spent
/// coin's value, so every input is credited `amount` to keep the balance
/// non-negative.
#[cfg(feature = "zcash")]
pub fn generate_v7_pq_deposit_tx_bytes(deposit_address: &str, amount: u64) -> Vec<u8> {
    use zcash_primitives::transaction::{Authorized, Transaction, TransactionData};
    use zcash_protocol::consensus::BranchId;
    use zcash_protocol::value::{ZatBalance, Zatoshis};
    use zcash_script::script::Code;
    use zcash_transparent::bundle::{Bundle, TxOut as ZcashTxOut};

    let vectors: near_sdk::serde_json::Value =
        near_sdk::serde_json::from_str(include_str!("../data/zip_0248_pq_vectors.json")).unwrap();
    let mixed = vectors["vectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "MIXED")
        .expect("MIXED vector");
    let tx = Transaction::read(
        &hex::decode(mixed["tx"].as_str().unwrap()).unwrap()[..],
        BranchId::Nu8,
    )
    .unwrap();
    let source = tx.transparent_bundle().unwrap();

    let script_pubkey =
        satoshi_bridge::network::Address::parse(deposit_address, Chain::ZcashTestnet)
            .or_else(|_| {
                satoshi_bridge::network::Address::parse(deposit_address, Chain::ZcashMainnet)
            })
            .expect("Invalid Zcash deposit address")
            .script_pubkey()
            .expect("Deposit address has no transparent script");
    let deposit = ZcashTxOut::new(
        Zatoshis::from_u64(amount).unwrap(),
        zcash_transparent::address::Script(Code(script_pubkey.to_bytes())),
    );
    let bundle = Bundle::from_parts(
        source.vin().to_vec(),
        vec![deposit],
        source.pq_inputs().to_vec(),
        source.pq_outputs().to_vec(),
        zcash_transparent::bundle::Authorized,
    );

    let input_count = (bundle.vin().len() + bundle.pq_inputs().len()) as u64;
    let pq_out: u64 = bundle
        .pq_outputs()
        .iter()
        .map(|o| o.value().into_u64())
        .sum();
    let balance = i64::try_from(input_count * amount - amount - pq_out).unwrap();
    let data = TransactionData::<Authorized>::from_parts_v7_balanced(
        BranchId::Nu8,
        tx.lock_time(),
        tx.expiry_height(),
        ZatBalance::from_i64(balance).unwrap(),
        |_| Some(Zatoshis::from_u64(amount).unwrap()),
        Zatoshis::ZERO,
        Some(bundle),
        None,
        None,
        None,
    )
    .expect("Unbalanced v7 deposit transaction");

    let mut bytes = Vec::new();
    data.freeze().unwrap().write(&mut bytes).unwrap();
    bytes
}

pub fn proof_json(
    tx_block_blockhash: String,
    tx_index: u64,
    merkle_proof: Vec<String>,
) -> near_sdk::serde_json::Value {
    near_sdk::serde_json::json!({
        "tx_block_blockhash": tx_block_blockhash,
        "tx_index": tx_index,
        "merkle_proof": merkle_proof,
        "coinbase_tx_id": "0101010101010101010101010101010101010101010101010101010101010101",
        "coinbase_merkle_proof": Vec::<String>::new(),
    })
}

/// Derive the compact form of `tx_bytes` from full transaction bytes, as a
/// relayer would off-chain.
#[cfg(feature = "zcash")]
pub fn compact_proof_json(tx_bytes: &[u8]) -> near_sdk::serde_json::Value {
    use near_sdk::json_types::Base64VecU8;
    use satoshi_bridge::zcash_utils::compact_txid::{
        empty_orchard_digest, empty_sapling_digest, V5_TX_VERSION_HEADER,
    };
    use zcash_primitives::transaction::txid::TxIdDigester;

    let tx = satoshi_bridge::WrappedTransaction::decode(tx_bytes, &Chain::ZcashMainnet)
        .expect("Invalid Zcash transaction");
    let digests = tx
        .inner_tx
        .digest(TxIdDigester, &())
        .expect("Failed to digest Zcash transaction");
    let transparent = digests
        .transparent_digests()
        .expect("Transaction has no transparent bundle");
    let b64 = |h: &blake2b_simd::Hash| Base64VecU8(h.as_bytes().to_vec());

    near_sdk::serde_json::json!({
        "version_header": V5_TX_VERSION_HEADER,
        "consensus_branch_id": u32::from(tx.inner_tx.consensus_branch_id()),
        "header_digest": b64(digests.header_digest()),
        "prevouts_digest": b64(&transparent.prevouts_digest),
        "sequence_digest": b64(&transparent.sequence_digest),
        "sapling_digest": digests
            .sapling_digest()
            .map_or_else(|| Base64VecU8(empty_sapling_digest().to_vec()), b64),
        "orchard_digest": digests.orchard_digest().map_or_else(
            || Base64VecU8(empty_orchard_digest(V5_TX_VERSION_HEADER).to_vec()),
            b64,
        ),
        "outputs": tx.output(),
    })
}

pub fn tool_err_msg(outcome: &Result<ExecutionFinalResult>) -> String {
    match outcome {
        Ok(res) => {
            let mut msg = "".to_string();
            for r in res.receipt_failures() {
                match r.clone().into_result() {
                    Ok(_) => {}
                    Err(err) => {
                        msg += &format!("{:?}", err);
                        msg += "\n";
                    }
                }
            }
            msg
        }
        Err(err) => err.to_string(),
    }
}

#[macro_export]
macro_rules! check {
    ($exec_func: expr) => {
        let outcome = $exec_func.await.unwrap();
        assert!(outcome.is_success() && outcome.receipt_failures().is_empty());
    };
    (print $exec_func: expr) => {
        let outcome = $exec_func.await;
        let err_msg = tool_err_msg(&outcome);
        println!("==>");
        if err_msg.is_empty() {
            let o = outcome.unwrap();
            println!("logs: {:#?}", o.logs());
        } else {
            println!("errors: {}", err_msg);
        }
        println!("<==");
    };
    (print $prefix: literal $exec_func: expr) => {
        let outcome = $exec_func.await;
        let err_msg = tool_err_msg(&outcome);
        println!("==>");
        if err_msg.is_empty() {
            let o = outcome.unwrap();
            println!("{} logs: {:#?}", $prefix, o.logs());
        } else {
            println!("{} errors: {}", $prefix, err_msg);
        }
        println!("<==");
    };
    (printr $exec_func: expr) => {
        let outcome = $exec_func.await;
        let err_msg = tool_err_msg(&outcome);
        println!("==>");
        if err_msg.is_empty() {
            let o = outcome.unwrap();
            println!("logs: {:#?}", o.logs());
            println!("");
            println!("return: {:#?}", o.json::<near_sdk::serde_json::Value>());
        } else {
            println!("errors: {}", err_msg);
        }
        println!("<==");
    };
    (printr $prefix: literal $exec_func: expr) => {
        let outcome = $exec_func.await;
        let err_msg = tool_err_msg(&outcome);
        println!("==>");
        if err_msg.is_empty() {
            let o = outcome.unwrap();
            println!("{} logs: {:#?}", $prefix, o.logs());
            println!("");
            println!(
                "{} return: {:#?}",
                $prefix,
                o.json::<near_sdk::serde_json::Value>()
            );
        } else {
            println!("{} errors: {}", $prefix, err_msg);
        }
        println!("<==");
    };
    (view $exec_func: expr) => {
        let query_result = $exec_func.await.unwrap();
        println!("{:?}", query_result);
    };
    (view $prefix: literal $exec_func: expr) => {
        let query_result = $exec_func.await.unwrap();
        println!("{} {:#?}", $prefix, query_result);
    };
    ($exec_func: expr, $err_info: expr) => {
        assert!(tool_err_msg(&$exec_func.await).contains($err_info));
    };
}
