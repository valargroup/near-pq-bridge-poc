//! Says what the bytes of a Zcash transaction mean: which coins it spends, whom it pays, who
//! signed, and what the script behind the coins requires.
use std::collections::HashMap;

use serde_json::{Value, json};
use zcash_primitives::transaction::{Transaction, v7::PqSighashVariant};
use zcash_protocol::consensus::BranchId;

use crate::{Res, text, zec};

const OP_DROP: u8 = 0x75;
const OP_NUMEQUAL: u8 = 0x9c;
const OP_CHECKPQSIG: u8 = 0xba;
const OP_CHECKPQSIGADD: u8 = 0xbc;

/// What this session knows about the addresses, keys and coins that a transaction names.
#[derive(Default)]
pub struct Names {
    /// What the address with this commitment is.
    pub places: HashMap<[u8; 32], String>,
    /// The operator who owns a key, given in hex.
    pub operators: HashMap<String, usize>,
    /// The value and address of each PQ coin, by its transaction ID and index.
    pub coins: HashMap<(String, u32), (u64, [u8; 32])>,
}

impl Names {
    /// Remembers the PQ coins a transaction makes.
    pub fn learn(&mut self, bytes: &[u8]) -> Res<()> {
        let tx = read(bytes)?;
        let id = zec::show(*tx.txid().as_ref());
        // The other outputs come first in the numbering.
        let first = tx.transparent_bundle().map_or(0, |t| t.vout.len());
        let outputs = tx.pq_parts().map_or(&[][..], |parts| parts.outputs());
        for (index, output) in outputs.iter().enumerate() {
            let coin = (output.value().into_u64(), *output.commitment());
            self.coins
                .insert((id.clone(), (first + index) as u32), coin);
        }
        Ok(())
    }

    fn place(&self, commitment: &[u8; 32]) -> &str {
        self.places
            .get(commitment)
            .map_or("an address outside this demo", String::as_str)
    }
}

/// One step of a script.
#[derive(Debug, PartialEq)]
enum Step<'a> {
    Push(&'a [u8]),
    Do(u8),
}

fn steps(mut script: &[u8]) -> Res<Vec<Step<'_>>> {
    let mut steps = vec![];
    while let Some((&op, rest)) = script.split_first() {
        let (skip, length) = match (op, rest) {
            (0..=75, _) => (0, op as usize),
            (0x4c, [n, ..]) => (1, *n as usize),
            (0x4d, [a, b, ..]) => (2, u16::from_le_bytes([*a, *b]) as usize),
            _ => {
                steps.push(Step::Do(op));
                script = rest;
                continue;
            }
        };
        let end = skip + length;
        steps.push(Step::Push(
            rest.get(skip..end).ok_or("the script is cut short")?,
        ));
        script = &rest[end..];
    }
    Ok(steps)
}

/// A rule of the form "this many of these keys must sign".
#[derive(Debug, PartialEq)]
struct Rule<'a> {
    tag: Option<&'a [u8]>,
    keys: Vec<&'a [u8]>,
    required: usize,
}

fn rule(body: &[u8]) -> Res<Rule<'_>> {
    let steps = steps(body)?;
    let (tag, steps) = match steps.as_slice() {
        [Step::Push(tag), Step::Do(OP_DROP), rest @ ..] => (Some(*tag), rest),
        all => (None, all),
    };
    let [
        checks @ ..,
        Step::Do(required @ 0x51..=0x60),
        Step::Do(OP_NUMEQUAL),
    ] = steps
    else {
        return Err("not a multisig rule".to_owned());
    };
    let keys = checks
        .chunks(2)
        .enumerate()
        .map(|(index, check)| match check {
            [Step::Push(key), Step::Do(OP_CHECKPQSIG)] if index == 0 => Ok(*key),
            [Step::Push(key), Step::Do(OP_CHECKPQSIGADD)] if index > 0 => Ok(*key),
            _ => Err("not a multisig rule".to_owned()),
        })
        .collect::<Res<_>>()?;
    Ok(Rule {
        tag,
        keys,
        required: (required - 0x50) as usize,
    })
}

fn read(bytes: &[u8]) -> Res<Transaction> {
    Transaction::read(bytes, BranchId::Nu9).map_err(text)
}

pub fn explain(bytes: &[u8], names: &Names) -> Res<Value> {
    let tx = read(bytes)?;
    let deltas = &tx.v7_fields().ok_or("not a v7 transaction")?.value_deltas;
    let fee = u64::try_from(-i64::from(deltas.fee)).map_err(text)?;

    let mut outputs = vec![];
    let mut paid = 0;
    for output in tx.transparent_bundle().iter().flat_map(|t| &t.vout) {
        let value = output.value().into_u64();
        paid += value;
        outputs.push(json!({ "value": value, "place": "the demo's supply of test coins" }));
    }
    let parts = tx.pq_parts();
    for output in parts.iter().flat_map(|parts| parts.outputs()) {
        let value = output.value().into_u64();
        paid += value;
        outputs.push(json!({
            "value": value,
            "place": names.place(output.commitment()),
            "address": zec::address(*output.commitment())?,
        }));
    }

    let mut inputs = vec![];
    // Only the demo's supply is spent this way, one coin at a time.
    for input in tx.transparent_bundle().iter().flat_map(|t| &t.vin) {
        inputs.push(json!({
            "txid": zec::show(*input.prevout().hash()), "index": input.prevout().n(),
            "value": paid + fee, "place": "the demo's supply of test coins",
        }));
    }
    let mut first_rule = Value::Null;
    let (mut signature_bytes, mut rule_bytes) = (0, 0);
    for input in parts.iter().flat_map(|parts| parts.inputs()) {
        let id = zec::show(*input.prevout().hash());
        let index = input.prevout().n();
        let mut shown = json!({ "txid": id, "index": index });
        if let Some((value, commitment)) = names.coins.get(&(id, index)) {
            shown["value"] = (*value).into();
            shown["place"] = names.place(commitment).into();
        }
        // With shared signatures only the first coin carries them.
        let script = &input.script_sig().0.0;
        if !script.is_empty() {
            let steps = steps(script)?;
            let [signatures @ .., Step::Push(body)] = steps.as_slice() else {
                return Err("the input has no rule".to_owned());
            };
            let rule = rule(body)?;
            if signatures.len() != rule.keys.len() {
                return Err("the input does not fit its rule".to_owned());
            }
            let mut keys = vec![];
            let mut signers = vec![];
            // The first key's signature is pushed last.
            for (key, signature) in rule.keys.iter().zip(signatures.iter().rev()) {
                let Step::Push(signature) = signature else {
                    return Err("the input has something other than signatures".to_owned());
                };
                let key = hex::encode(key);
                let operator = names.operators.get(&key);
                signature_bytes += signature.len();
                if !signature.is_empty() {
                    signers.push(operator);
                }
                keys.push(json!({
                    "operator": operator, "key": key, "signed": !signature.is_empty(),
                }));
            }
            rule_bytes += body.len();
            shown["signers"] = json!(signers);
            if first_rule.is_null() {
                first_rule = json!({
                    "tag": rule.tag.map(hex::encode), "required": rule.required, "keys": keys,
                    "hex": hex::encode(body),
                });
            }
        }
        inputs.push(shown);
    }

    Ok(json!({
        "version": 7,
        "expires": u32::from(tx.expiry_height()),
        "shared": parts.is_some_and(|p| p.sighash_variant() == PqSighashVariant::Shared),
        "inputs": inputs,
        "outputs": outputs,
        "fee": fee,
        "rule": first_rule,
        "sizes": {
            "signatures": signature_bytes,
            "rules": rule_bytes,
            "rest": bytes.len() - signature_bytes - rule_bytes,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zec::{Coin, Committee, Payment, Unsigned};

    fn keys() -> Vec<[u8; 40]> {
        (1..=3).map(|n| [n; 40]).collect()
    }

    #[test]
    fn reads_the_rule_of_a_vault_and_of_a_deposit_address() {
        let committee = Committee::new(2, &keys()).unwrap();
        let tag = [9; 32];
        for tag in [None, Some(&tag)] {
            let body = committee.body(tag);
            let rule = rule(&body).unwrap();
            assert_eq!(rule.tag, tag.map(|t| &t[..]));
            assert_eq!(rule.required, 2);
            assert_eq!(rule.keys, keys().iter().collect::<Vec<_>>());
        }
        assert!(rule(&committee.body(None)[1..]).is_err());
    }

    #[test]
    fn says_what_a_shared_payment_does() {
        let committee = Committee::new(2, &keys()).unwrap();
        let vault = committee.commitment(None);
        let coin = |index| Coin {
            txid: [7; 32],
            index,
            value: 100,
            commitment: vault,
        };
        let wallet = [5; 32];
        let payments = [
            Payment {
                value: 120,
                commitment: wallet,
            },
            Payment {
                value: 50,
                commitment: vault,
            },
        ];
        let unsigned = Unsigned::new(&[coin(0), coin(1)], &payments, 500, true).unwrap();
        // The first and the third key sign.
        let signatures = [1, 3].map(|n| (vec![n; 40], vec![n; 7_812]));
        let script = committee.input_script(None, &signatures);
        let tx = unsigned.finish(vec![script]).unwrap();
        let bytes = zec::encode(&tx).unwrap();

        let mut names = Names::default();
        names.places.insert(vault, "the vault".to_owned());
        names.places.insert(wallet, "a wallet".to_owned());
        for (operator, key) in keys().iter().enumerate() {
            names.operators.insert(hex::encode(key), operator);
        }
        for index in 0..2 {
            let id = zec::show([7; 32]);
            names.coins.insert((id, index), (100, vault));
        }
        let said = explain(&bytes, &names).unwrap();
        assert_eq!(said["fee"], 30);
        assert_eq!(said["shared"], true);
        assert_eq!(said["expires"], 500);
        assert_eq!(said["inputs"][0]["signers"], json!([0, 2]));
        assert_eq!(said["inputs"][1]["signers"], Value::Null);
        assert_eq!(said["inputs"][1]["place"], "the vault");
        assert_eq!(said["outputs"][0]["value"], 120);
        assert_eq!(said["outputs"][0]["place"], "a wallet");
        assert_eq!(said["rule"]["required"], 2);
        assert_eq!(said["rule"]["keys"][1]["signed"], false);
        assert_eq!(said["sizes"]["signatures"], 2 * 7_812);

        // Its own outputs can be named when a later transaction spends them.
        names.learn(&bytes).unwrap();
        let id = zec::show(*tx.txid().as_ref());
        assert_eq!(names.coins[&(id, 1)], (50, vault));
    }
}
