//! The bridge wasm is built with immediate-abort panics: a Rust-level panic
//! (overflow check, bounds check) is a bare wasm trap with no message. These
//! tests run against that wasm and pin the properties the change must keep:
//! such a panic still aborts the call, no state from the aborted call
//! survives, user funds are refunded, and explicit errors keep their text.

mod setup;
use setup::*;

use bitcoin::{Amount, TxOut};
use near_sdk::serde_json::json;
use near_workspaces::result::ExecutionFinalResult;
use satoshi_bridge::network::{Address, Chain};

#[cfg(feature = "zcash")]
const CHAIN: &str = "ZcashTestnet";
#[cfg(not(feature = "zcash"))]
const CHAIN: &str = "BitcoinMainnet";

#[cfg(feature = "zcash")]
const TARGET_ADDRESS: &str = "tmD67UTsZ4iBbhCae4D43k1x8fhFNhwd4Jn";
#[cfg(not(feature = "zcash"))]
const TARGET_ADDRESS: &str = "1PAGsaT5vDz6hjzvuenSw33hWzESTR3ZHQ";

const DEPOSIT_TXID: &str = "c6774e76452c36bba6c357653f620a4364fc063ba021e2acf6049f8d9e6b0234";
const BLOCK_HASH: &str = "0000000000000c3f818b0b6374c609dd8e548a0a9e61065e942cd466c426e00d";
const UTXO_VALUE: u64 = 500_000;

fn chain() -> Chain {
    match CHAIN {
        "ZcashTestnet" => Chain::ZcashTestnet,
        _ => Chain::BitcoinMainnet,
    }
}

fn script_pubkey(address: &str) -> bitcoin::ScriptBuf {
    Address::parse(address, chain())
        .unwrap()
        .script_pubkey()
        .unwrap()
}

fn failure_text(outcome: &ExecutionFinalResult) -> String {
    outcome
        .receipt_failures()
        .iter()
        .map(|f| format!("{:?}", f))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Everything a failed withdrawal must leave untouched.
#[derive(Debug, PartialEq)]
struct Snapshot {
    alice_nbtc: u128,
    bridge_nbtc: u128,
    utxos: Vec<String>,
    pending_infos: usize,
}

async fn snapshot(context: &Context) -> Snapshot {
    let mut utxos: Vec<String> = context
        .get_utxos_paged()
        .await
        .unwrap()
        .keys()
        .cloned()
        .collect();
    utxos.sort();
    Snapshot {
        alice_nbtc: context.ft_balance_of("alice").await.unwrap().0,
        bridge_nbtc: context
            .ft_balance_of_by_account_id(context.bridge_contract.id())
            .await
            .unwrap()
            .0,
        utxos,
        pending_infos: context.get_btc_pending_infos_paged().await.unwrap().len(),
    }
}

/// A context where alice holds nBTC backed by one bridge UTXO of `UTXO_VALUE`.
async fn context_with_deposit(
    worker: &near_workspaces::Worker<near_workspaces::network::Sandbox>,
) -> (Context, OutPoint) {
    let context = Context::new(worker, Some(CHAIN.to_string())).await;
    check!(context.storage_deposit("nbtc", "alice"));

    let deposit_msg = DepositMsg {
        recipient_id: context.get_account_by_name("alice").sdk_id(),
        post_actions: None,
        extra_msg: None,
        safe_deposit: cfg!(feature = "zcash")
            .then(|| satoshi_bridge::SafeDepositMsg { msg: String::new() }),
        refund_address: None,
    };
    let deposit_address = context
        .get_user_deposit_address(deposit_msg.clone())
        .await
        .unwrap();
    check!(context.verify_deposit_v2(
        "relayer",
        deposit_msg,
        generate_transaction_bytes(
            vec![(DEPOSIT_TXID, 1, None)],
            vec![
                ("1MgiBKohM2poApYamQadp21vJrNyh5T19G", 90000),
                (deposit_address.as_str(), UTXO_VALUE),
            ],
        ),
        1,
        proof_json(BLOCK_HASH.to_string(), 1, vec![])
    ));

    let utxos = context.get_utxos_paged().await.unwrap();
    assert_eq!(utxos.len(), 1);
    let key = utxos.keys().next().unwrap().split('@').collect::<Vec<_>>();
    let outpoint = OutPoint {
        txid: key[0].parse().unwrap(),
        vout: key[1].parse().unwrap(),
    };
    (context, outpoint)
}

/// A well-formed withdrawal of `amount` nBTC spending `input`.
async fn valid_withdraw_msg(
    context: &Context,
    input: OutPoint,
    amount: u128,
) -> TokenReceiverMessage {
    let config = context.get_bridge_config().await.unwrap();
    let gas_fee = 10_000u128;
    let recipient = amount - config.withdraw_bridge_fee.get_fee(amount) - gas_fee;
    let change = u128::from(UTXO_VALUE) - recipient - gas_fee;
    TokenReceiverMessage::Withdraw {
        target_btc_address: TARGET_ADDRESS.to_string(),
        input: vec![input],
        output: vec![
            TxOut {
                value: Amount::from_sat(recipient as u64),
                script_pubkey: script_pubkey(TARGET_ADDRESS),
            },
            TxOut {
                value: Amount::from_sat(change as u64),
                script_pubkey: script_pubkey(&context.get_change_address().await.unwrap()),
            },
        ],
        max_gas_fee: None,
        chain_specific_data: None,
    }
}

/// `overflow-checks = true` must survive the panic strategy change: an
/// arithmetic underflow has to abort the call, not wrap. `len - from_index`
/// in the paged views underflows for an index past the end. Had it wrapped,
/// the call would succeed and return an empty page.
#[tokio::test]
async fn test_arithmetic_overflow_still_aborts() {
    let worker = near_workspaces::sandbox().await.unwrap();
    let context = Context::new(&worker, Some(CHAIN.to_string())).await;

    let in_range = context
        .bridge_contract
        .call("get_accounts_paged")
        .args_json(json!({ "from_index": 0 }))
        .view()
        .await;
    assert!(in_range.is_ok(), "{in_range:?}");

    let past_the_end = context
        .bridge_contract
        .call("get_accounts_paged")
        .args_json(json!({ "from_index": 1_000_000 }))
        .view()
        .await;
    let err = format!(
        "{:?}",
        past_the_end.expect_err("an underflow must abort the call")
    );
    println!("underflow in a view: {err}");
    assert!(
        err.contains("Unreachable"),
        "expected a wasm trap, got: {err}"
    );
}

/// A withdrawal that fails after the bridge already removed the UTXO from its
/// available set must leave no trace: the UTXO is back, the nBTC is refunded
/// and nothing is pending. The outputs exceed the inputs, which the fee
/// computation rejects with an explicit message.
#[tokio::test]
async fn test_failed_withdraw_rolls_back_state_and_refunds() {
    let worker = near_workspaces::sandbox().await.unwrap();
    let (context, input) = context_with_deposit(&worker).await;
    let before = snapshot(&context).await;

    let outcome = context
        .do_withdraw(
            "alice",
            "bridge",
            200_000,
            TokenReceiverMessage::Withdraw {
                target_btc_address: TARGET_ADDRESS.to_string(),
                input: vec![input],
                output: vec![TxOut {
                    value: Amount::from_sat(UTXO_VALUE + 1),
                    script_pubkey: script_pubkey(TARGET_ADDRESS),
                }],
                max_gas_fee: None,
                chain_specific_data: None,
            },
        )
        .await
        .unwrap();

    let text = failure_text(&outcome);
    assert!(
        text.contains("The output amount exceeds the input amount"),
        "expected the explicit error, got: {text}"
    );
    assert_eq!(snapshot(&context).await, before);
}

/// An out-of-range input index is rejected with a message, and the pending
/// withdrawal is still signable afterwards.
#[tokio::test]
async fn test_invalid_sign_index_has_a_message() {
    let worker = near_workspaces::sandbox().await.unwrap();
    let (context, input) = context_with_deposit(&worker).await;
    let msg = valid_withdraw_msg(&context, input, 200_000).await;
    check!(context.do_withdraw("alice", "bridge", 200_000, msg));

    let pending_id = context
        .get_btc_pending_infos_paged()
        .await
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    let outcome = context
        .sign_btc_transaction("alice", &pending_id, 7, 0)
        .await
        .unwrap();
    let text = failure_text(&outcome);
    assert!(text.contains("Invalid sign index"), "got: {text}");
    context.get_btc_pending_infos_paged().await.unwrap()[&pending_id].assert_pending_sign();

    check!(context.sign_btc_transaction("alice", &pending_id, 0, 0));
    context.get_btc_pending_infos_paged().await.unwrap()[&pending_id].assert_pending_verify();
}

/// A Rust-level panic inside a callback, with the user's nBTC already sitting
/// in the bridge. The light client reports a height so large that
/// `last_block_height + expiry_height_gap` overflows `u32` in
/// `ft_on_transfer_callback`. The callback must trap, and the token contract
/// must then refund the whole amount: a silent trap may not strand funds.
#[cfg(feature = "zcash")]
#[tokio::test]
async fn test_trap_in_withdraw_callback_refunds() {
    let worker = near_workspaces::sandbox().await.unwrap();
    let (context, input) = context_with_deposit(&worker).await;
    let msg = valid_withdraw_msg(&context, input, 200_000).await;
    let before = snapshot(&context).await;

    context.set_light_client_block_height(u32::MAX - 10).await;
    let outcome = context
        .do_withdraw("alice", "bridge", 200_000, msg)
        .await
        .unwrap();

    let text = failure_text(&outcome);
    println!("overflow in ft_on_transfer_callback: {text}");
    assert!(
        text.contains("`unreachable` opcode was executed"),
        "expected a wasm trap, got: {text}"
    );
    assert_eq!(snapshot(&context).await, before);
}
