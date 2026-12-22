//! Checks the parts the design depends on, against a running node:
//! a tagged 11-of-16 deposit coin can be spent, and many vault coins can share 11 signatures.
//! Usage: spike NODE_URL COOKIE_FILE COINS [FIXTURE_FILE]
use std::time::Instant;

use near_pq_stack::{
    Res,
    node::Node,
    text,
    zec::{self, Coin, Committee, Payment, Unsigned},
};
use serde_json::json;
use zcash_transparent::pq::bonsai::{KeyMode, SigningKey};

fn mined(node: &Node, heights: std::ops::Range<u32>) -> Res<Vec<([u8; 32], u32, u64)>> {
    heights
        .map(|height| {
            let block = node.call("getblock", json!([height.to_string(), 2]))?;
            let tx = &block["tx"][0];
            let value = tx["vout"][0]["valueZat"].as_u64().ok_or("no value")?;
            Ok((txid(tx["txid"].as_str().unwrap_or_default())?, 0, value))
        })
        .collect()
}

fn txid(hex: &str) -> Res<[u8; 32]> {
    let mut bytes: [u8; 32] = hex::decode(hex).map_err(text)?.try_into().map_err(text)?;
    bytes.reverse();
    Ok(bytes)
}

fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let node = Node {
        url: args[0].clone(),
        cookie: args[1].clone().into(),
    };
    let count: usize = args[2].parse().map_err(text)?;
    let start = Instant::now();
    let custody = SigningKey::from_seed(KeyMode::Custody, &[77; 60]);
    println!("one custody key: {:?}", start.elapsed());
    let start = Instant::now();
    zec::sign(&custody, &[1; 32])?;
    println!("one custody signature: {:?}", start.elapsed());
    let start = Instant::now();
    let keys: Vec<SigningKey> = (0..16)
        .map(|i| SigningKey::from_seed(KeyMode::Regular, &[i; 60]))
        .collect();
    println!("16 keys: {:?}", start.elapsed());
    let public: Vec<[u8; 40]> = keys
        .iter()
        .map(SigningKey::public_key)
        .collect();
    let committee = Committee::new(11, &public)?;
    let sign = |digest: &[u8; 32], signers: usize| -> Res<Vec<(Vec<u8>, Vec<u8>)>> {
        std::thread::scope(|s| {
            let threads: Vec<_> = (0..signers)
                .map(|i| {
                    let (key, public) = (&keys[i], &public[i]);
                    s.spawn(move || Ok((public.to_vec(), zec::sign(key, digest)?)))
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        })
    };

    if node.height()? < 210 {
        node.mine(210 - node.height()?)?;
    }
    let tag = zec::deposit_tag(b"alice.near");
    let vault = committee.commitment(None);
    let deposit = committee.commitment(Some(&tag));
    let value = 1_000_000;
    let mut payments = vec![Payment { value, commitment: deposit }];
    payments.extend((0..count).map(|_| Payment { value, commitment: vault }));
    let paid = value * payments.len() as u64;
    // Each run spends the reward of an early block that no other run has spent.
    let first = std::env::var("REWARD").map_or(Ok(1), |h| h.parse()).map_err(text)?;
    let coinbase = mined(&node, first..first + 1)?;
    let change = coinbase[0].2 - paid - zec::fee(1, 100, payments.len() + 1, false)?;
    payments.push(Payment { value: change, commitment: vault });
    let expiry = node.height()? + 40;
    let funding = zec::fund(&coinbase, &payments, expiry)?;
    println!("funding: {}", node.send(&zec::encode(&funding)?)?);
    node.mine(1)?;
    let coin = |index: usize| Coin {
        txid: *funding.txid().as_ref(),
        index: index as u32,
        value: payments[index].value,
        commitment: payments[index].commitment,
    };

    let spend = |coins: &[Coin], tag: Option<&[u8; 32]>, shared: bool, signers: usize| -> Res<_> {
        let fee = zec::fee(coins.len(), committee.input_script_len(tag), 1, shared)?;
        let total: u64 = coins.iter().map(|c| c.value).sum();
        let to = [Payment { value: total - fee, commitment: vault }];
        let unsigned = Unsigned::new(coins, &to, expiry, shared)?;
        let start = Instant::now();
        let scripts = unsigned
            .digests()?
            .iter()
            .map(|d| Ok(committee.input_script(tag, &sign(d, signers)?)))
            .collect::<Res<Vec<_>>>()?;
        let signing = start.elapsed();
        let tx = unsigned.finish(scripts)?;
        assert_eq!(unsigned.txid()?, *tx.txid().as_ref());
        let bytes = zec::encode(&tx)?;
        println!(
            "{} coins, shared {shared}, {signers} signers: {} bytes, fee {fee}, signed in {signing:?}, local check {:?}",
            coins.len(), bytes.len(), unsigned.check(&tx)
        );
        let start = Instant::now();
        let sent = node.send(&bytes);
        println!("  node: {sent:?} in {:?}", start.elapsed());
        Ok(sent)
    };

    println!("ten signatures on a tagged deposit:");
    assert!(spend(&[coin(0)], Some(&tag), false, 10)?.is_err());
    println!("eleven signatures on a tagged deposit:");
    spend(&[coin(0)], Some(&tag), false, 11)?.map_err(|e| format!("tagged: {e}"))?;
    println!("a shared authorization:");
    let coins: Vec<Coin> = (1..=count).map(coin).collect();
    let (few, many) = coins.split_at(3);
    assert!(spend(many, None, true, 10)?.is_err());
    let txid = spend(many, None, true, 11)?.map_err(|e| format!("shared: {e}"))?;
    if let Some(path) = args.get(3) {
        // The contract's tests rebuild this transaction from what is public.
        let fee = zec::fee(many.len(), committee.input_script_len(None), 1, true)?;
        let mut coin_txid = many[0].txid;
        coin_txid.reverse();
        let fixture = json!({
            "required": 11,
            "public_keys": public.iter().map(hex::encode).collect::<Vec<_>>(),
            "vault_commitment": hex::encode(vault),
            "tag": hex::encode(tag),
            "deposit_commitment": hex::encode(deposit),
            "coin_txid": hex::encode(coin_txid),
            "first_index": many[0].index,
            "count": many.len(),
            "coin_value": value,
            "expiry": expiry,
            "fee": fee,
            "deposit_fee": zec::fee(1, committee.input_script_len(Some(&tag)), 1, false)?,
            "txid": txid,
        });
        let json = serde_json::to_string_pretty(&fixture).map_err(text)?;
        std::fs::write(path, json + "\n").map_err(text)?;
    }
    spend(few, None, false, 11)?.map_err(|e| format!("separate: {e}"))?;
    node.mine(1)?;
    let block = node.call("getblock", json!([node.height()?.to_string(), 1]))?;
    println!("mined together: {} transactions", block["tx"].as_array().map_or(0, Vec::len));
    Ok(())
}
