//! The shared private Zcash chain: mining on demand, test coins, and the relay that gives
//! NEAR's light client every block header.
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Res,
    near::{Call, NEAR, Near},
    node::Node,
    text,
    zec::{self, Payment},
};

/// Every upgrade is active from here on. It matches deploy/zakurad.toml.
pub const UPGRADES: u32 = 103;
/// Mined coins can be spent after this many blocks.
const MATURITY: u32 = 100;
/// The time between two blocks while someone is waiting for one.
const BLOCK_TIME: Duration = Duration::from_millis(900);

/// A coin of the test treasury, which anyone can spend.
struct Money {
    txid: [u8; 32],
    index: u32,
    value: u64,
    /// The first height at which it can be spent.
    ready: u32,
}

struct Tip {
    height: u32,
    mined: Instant,
}

pub struct Chain {
    pub node: Node,
    near: Near,
    /// The light client's account.
    pub light: String,
    treasury: Mutex<Vec<Money>>,
    tip: Mutex<Tip>,
}

/// Where a transaction was mined.
#[derive(Clone, Debug)]
pub struct Mined {
    pub height: u32,
    pub block: String,
}

impl Chain {
    /// Mines the first blocks and starts the light client from the last one of them.
    pub fn start(node: Node, near: Near, light: &str, code: &[u8], root: &str) -> Res<Self> {
        let first = UPGRADES + 10;
        let height = node.height()?;
        if height < first {
            node.mine(first - height)?;
        }
        let height = node.height()?;
        let mut treasury = vec![];
        for reward in 1..height {
            treasury.push(reward_at(&node, reward)?);
        }
        near.create(root, light, 10_000 * NEAR, Some(code), None)?;
        let header = Header::read(&node, height)?;
        let init = json!({ "args": {
            "genesis_block_hash": header.hash,
            "genesis_block_height": height,
            // The chain has no proof of work. Header links and inclusion are still checked.
            "skip_pow_verification": true,
            "gc_threshold": 1_000_000,
            "network": "Testnet",
            "genesis_block": header.json(),
        }});
        near.call(light, Call::json(light, "init", init))?;
        let role = json!({ "role": "UnrestrictedSubmitBlocks", "account_id": light });
        near.call(light, Call::json(light, "acl_grant_role", role))?;
        let tip = Tip {
            height,
            mined: Instant::now(),
        };
        Ok(Self {
            node,
            near,
            light: light.to_owned(),
            treasury: Mutex::new(treasury),
            tip: Mutex::new(tip),
        })
    }

    pub fn height(&self) -> u32 {
        self.tip.lock().map_or(0, |tip| tip.height)
    }

    /// Mines one block and relays its header, unless another caller just did.
    fn advance(&self) -> Res<()> {
        let mut tip = self.tip.lock().map_err(text)?;
        let age = tip.mined.elapsed();
        if age < BLOCK_TIME {
            drop(tip);
            std::thread::sleep(BLOCK_TIME - age);
            return Ok(());
        }
        self.node.mine(1)?;
        let height = tip.height + 1;
        let header = Header::read(&self.node, height)?;
        let mut args = 1u32.to_le_bytes().to_vec();
        args.extend(header.borsh());
        let submit = Call {
            contract: &self.light,
            method: "submit_blocks",
            args,
            tgas: 300,
            deposit: NEAR,
        };
        self.near.call(&self.light, submit)?;
        *tip = Tip {
            height,
            mined: Instant::now(),
        };
        let mut treasury = self.treasury.lock().map_err(text)?;
        treasury.push(reward_at(&self.node, height)?);
        Ok(())
    }

    /// Mines until `txid` has this many confirmations and NEAR knows the blocks.
    pub fn confirm(&self, txid: &str, confirmations: u32) -> Res<Mined> {
        for _ in 0..200 {
            if let Some(mined) = self.mined(txid)?
                && self.height() + 1 >= mined.height + confirmations
            {
                return Ok(mined);
            }
            self.advance()?;
        }
        Err("the transaction was not mined".to_owned())
    }

    fn mined(&self, txid: &str) -> Res<Option<Mined>> {
        let tx = self.node.call("getrawtransaction", json!([txid, 1]))?;
        let height = tx["height"].as_i64().unwrap_or(-1);
        let Ok(height) = u32::try_from(height) else {
            return Ok(None);
        };
        let block = self.node.call("getblockhash", json!([height]))?;
        let block = block.as_str().unwrap_or_default().to_owned();
        Ok((height > 0).then_some(Mined { height, block }))
    }

    /// Sends test coins. Returns the transaction ID and its bytes; payment `n` is output
    /// `n + 1`, after the treasury's change.
    pub fn pay(&self, payments: &[Payment]) -> Res<(String, Vec<u8>)> {
        let height = self.height();
        let need: u64 = payments.iter().map(|p| p.value + 10_000).sum::<u64>() + 20_000;
        let money = {
            let mut treasury = self.treasury.lock().map_err(text)?;
            let ready = |m: &Money| m.ready <= height + 1 && m.value >= need;
            // The smallest coin that is enough, so that large ones last.
            let best = (0..treasury.len())
                .filter(|i| ready(&treasury[*i]))
                .min_by_key(|i| treasury[*i].value)
                .ok_or("the test treasury has no coin that large; try a smaller amount")?;
            treasury.swap_remove(best)
        };
        let coin = (money.txid, money.index, money.value);
        let (tx, change) = zec::fund(coin, payments, height + 40)?;
        let bytes = zec::encode(&tx)?;
        let sent = self.node.send(&bytes);
        let left = match &sent {
            Ok(_) => Money {
                txid: *tx.txid().as_ref(),
                index: 0,
                value: change,
                ready: height + 2,
            },
            Err(_) => money,
        };
        self.treasury.lock().map_err(text)?.push(left);
        Ok((sent?, bytes))
    }

    /// The proof that `txid` is in its block, as the bridge contract takes it.
    pub fn proof(&self, txid: &str, mined: &Mined) -> Res<Value> {
        let block = self.node.call("getblock", json!([mined.block, 1]))?;
        let ids = block["tx"]
            .as_array()
            .ok_or("the block lists no transactions")?;
        let ids: Vec<[u8; 32]> = ids
            .iter()
            .map(|id| zec::parse_id(id.as_str().unwrap_or_default()))
            .collect::<Res<_>>()?;
        let own = zec::parse_id(txid)?;
        let index = ids.iter().position(|id| *id == own);
        let index = index.ok_or("the block does not have the transaction")?;
        Ok(json!({
            "tx_block_blockhash": mined.block,
            "tx_index": index,
            "merkle_proof": merkle_path(ids.clone(), index),
            "coinbase_tx_id": zec::show(ids[0]),
            "coinbase_merkle_proof": merkle_path(ids, 0),
        }))
    }
}

fn reward_at(node: &Node, height: u32) -> Res<Money> {
    let block = node.call("getblock", json!([height.to_string(), 2]))?;
    let tx = &block["tx"][0];
    Ok(Money {
        txid: zec::parse_id(tx["txid"].as_str().unwrap_or_default())?,
        index: 0,
        value: tx["vout"][0]["valueZat"]
            .as_u64()
            .ok_or("a block without a reward")?,
        ready: height + MATURITY,
    })
}

fn double_sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(Sha256::digest(bytes)).into()
}

/// The siblings of leaf `index` on its way to the root, as printed IDs.
fn merkle_path(mut row: Vec<[u8; 32]>, mut index: usize) -> Vec<String> {
    let mut path = vec![];
    while row.len() > 1 {
        if row.len() % 2 == 1 {
            row.extend(row.last().copied());
        }
        path.push(zec::show(row[index ^ 1]));
        row = row
            .chunks(2)
            .map(|pair| double_sha256(&pair.concat()))
            .collect();
        index /= 2;
    }
    path
}

/// A block header of 140 bytes and a 1,344-byte solution.
struct Header {
    hash: String,
    raw: Vec<u8>,
}

const FIXED: usize = 140;
const SOLUTION: usize = 1_344;

impl Header {
    fn read(node: &Node, height: u32) -> Res<Self> {
        let raw = node.call("getblockheader", json!([height.to_string(), false]))?;
        let raw = hex::decode(raw.as_str().unwrap_or_default()).map_err(text)?;
        if raw.len() != FIXED + 3 + SOLUTION {
            return Err(format!("a block header of {} bytes", raw.len()));
        }
        let hash = zec::show(double_sha256(&raw));
        Ok(Self { hash, raw })
    }

    /// As the light client's `submit_blocks` takes it: the same fields in the same order,
    /// but with a four-byte length before the solution.
    fn borsh(&self) -> Vec<u8> {
        let length = (SOLUTION as u32).to_le_bytes();
        [&self.raw[..FIXED], &length, &self.raw[FIXED + 3..]].concat()
    }

    fn json(&self) -> Value {
        let id = |from: usize| {
            let bytes: [u8; 32] = self.raw[from..from + 32].try_into().expect("32 bytes");
            zec::show(bytes)
        };
        let number =
            |from: usize| u32::from_le_bytes(self.raw[from..from + 4].try_into().expect("4 bytes"));
        json!({
            "version": number(0) as i32,
            "prev_block_hash": id(4),
            "merkle_root": id(36),
            "block_commitments": id(68),
            "time": number(100),
            "bits": number(104),
            "nonce": id(108),
            "solution": hex::encode(&self.raw[FIXED + 3..]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merkle_path_leads_to_the_root() {
        let leaves: Vec<[u8; 32]> = (0..5).map(|i| [i; 32]).collect();
        let pair = |a: [u8; 32], b: [u8; 32]| double_sha256(&[a, b].concat());
        let (ab, cd, ee) = (
            pair(leaves[0], leaves[1]),
            pair(leaves[2], leaves[3]),
            pair(leaves[4], leaves[4]),
        );
        let path = merkle_path(leaves.clone(), 3);
        let expected = [leaves[2], ab, pair(ee, ee)].map(zec::show);
        assert_eq!(path, expected);
        assert_eq!(merkle_path(leaves, 4)[2], zec::show(pair(ab, cd)));
    }
}
