//! What the bridge contract on NEAR has approved. Every signer reads this for itself.
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Res,
    near::Near,
    text,
    zec::{self, Coin, Committee, Unsigned},
};

#[derive(Deserialize)]
struct CommitteeView {
    required: usize,
    public_keys: Vec<String>,
}

/// The committees of a bridge, by epoch.
pub fn committees(near: &Near, bridge: &str) -> Res<Vec<(Committee, Vec<[u8; 40]>)>> {
    let views: Vec<CommitteeView> = near.view(bridge, "get_committees", json!({}))?;
    views
        .iter()
        .map(|view| {
            let keys = view.public_keys.iter().map(|k| public_key(k));
            let keys = keys.collect::<Res<Vec<_>>>()?;
            Ok((Committee::new(view.required, &keys)?, keys))
        })
        .collect()
}

pub fn public_key(hex: &str) -> Res<[u8; 40]> {
    let bytes = hex::decode(hex).map_err(text)?;
    bytes.try_into().map_err(|_| "not a Bonsai key".to_owned())
}

/// Where a coin is locked: the committee's epoch and, for a deposit, the address tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lock {
    pub epoch: usize,
    pub tag: Option<[u8; 32]>,
}

impl Lock {
    /// Reads the contract's `pq/<epoch>/<tag>`.
    pub fn parse(path: &str) -> Res<Self> {
        let (epoch, tag) = path
            .strip_prefix("pq/")
            .and_then(|rest| rest.split_once('/'))
            .ok_or("not a committee's coin")?;
        let tag = match tag {
            "" => None,
            tag => Some(hex::decode(tag).map_err(text)?.try_into().map_err(text)?),
        };
        let epoch = epoch.parse().map_err(text)?;
        Ok(Self { epoch, tag })
    }
}

/// A transaction the contract approved and waits for.
pub struct Approved {
    pub unsigned: Unsigned,
    pub locks: Vec<Lock>,
    pub fee: u64,
    /// The bytes of the transaction without signatures, as the contract stores them.
    pub bytes: Vec<u8>,
}

/// Reads the transaction `txid` from the bridge and rebuilds it. The rebuilt transaction
/// must have the same ID, so nothing in it can differ from what the contract approved.
pub fn read(
    near: &Near,
    bridge: &str,
    committees: &[(Committee, Vec<[u8; 40]>)],
    txid: &str,
    shared: bool,
) -> Res<Approved> {
    let mut found: Value = near.view(
        bridge,
        "list_btc_pending_infos",
        json!({ "btc_pending_ids": [txid] }),
    )?;
    let info = found[txid].take();
    if info.is_null() {
        return Err("the bridge contract has not approved this transaction".to_owned());
    }
    if !info["state"].to_string().contains("\"PendingVerify\"") {
        return Err("the bridge contract is not waiting for this transaction".to_owned());
    }
    let bytes: Vec<u8> =
        serde_json::from_value(info["tx_bytes_with_sign"].clone()).map_err(text)?;
    let (prevouts, payments, expiry) = zec::effects(&bytes)?;
    let spent = info["vutxos"].as_array().ok_or("no coins in the record")?;
    if spent.len() != prevouts.len() {
        return Err("the record lists other coins than the transaction".to_owned());
    }
    let mut coins = vec![];
    let mut locks = vec![];
    for (coin, (prev_txid, index)) in spent.iter().zip(prevouts) {
        let coin = &coin["Current"];
        let lock = Lock::parse(coin["path"].as_str().unwrap_or_default())?;
        let (committee, _) = committees.get(lock.epoch).ok_or("unknown committee")?;
        coins.push(Coin {
            txid: prev_txid,
            index,
            value: amount(&coin["balance"])?,
            commitment: committee.commitment(lock.tag.as_ref()),
        });
        locks.push(lock);
    }
    if shared && locks.iter().any(|lock| *lock != locks[0]) {
        return Err("only coins at one address can share signatures".to_owned());
    }
    let total: u64 = coins.iter().map(|c| c.value).sum();
    let paid: u64 = payments.iter().map(|p| p.value).sum();
    let unsigned = Unsigned::new(&coins, &payments, expiry, shared)?;
    if zec::show(unsigned.txid()?) != txid {
        return Err("the record does not match the transaction ID".to_owned());
    }
    Ok(Approved {
        unsigned,
        locks,
        fee: total - paid,
        bytes,
    })
}

/// NEAR contracts write large numbers as strings.
pub fn amount(value: &Value) -> Res<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .ok_or_else(|| format!("not an amount: {value}"))
}
