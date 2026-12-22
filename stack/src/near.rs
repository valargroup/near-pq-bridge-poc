//! A small NEAR client: signs transactions and reads contract views over JSON-RPC.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use borsh::BorshSerialize;
use ed25519_dalek::{Signer, SigningKey};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Res, text};

pub const TGAS: u64 = 1_000_000_000_000;
pub const NEAR: u128 = 1_000_000_000_000_000_000_000_000;

/// How long to keep trying to get a transaction run. A node with much to do can take a while.
const PATIENCE: Duration = Duration::from_secs(180);
/// How long a new account can take to be in a final block.
const NEW_ACCOUNT: Duration = Duration::from_secs(30);

/// An ed25519 public key as NEAR encodes it, after the key type byte.
#[derive(BorshSerialize, Clone)]
struct PublicKey(u8, [u8; 32]);

#[derive(BorshSerialize, Clone)]
enum Permission {
    #[allow(dead_code, reason = "keeps the number of the variant after it")]
    FunctionCall,
    FullAccess,
}

#[derive(BorshSerialize, Clone)]
struct AccessKey {
    nonce: u64,
    permission: Permission,
}

/// The first actions of NEAR's list, in its order.
#[derive(BorshSerialize, Clone)]
enum Action {
    CreateAccount,
    DeployContract(Vec<u8>),
    FunctionCall {
        method: String,
        args: Vec<u8>,
        gas: u64,
        deposit: u128,
    },
    Transfer(u128),
    #[allow(dead_code, reason = "keeps the number of the variant after it")]
    Stake,
    AddKey(PublicKey, AccessKey),
}

#[derive(BorshSerialize, Clone)]
struct Transaction {
    signer_id: String,
    public_key: PublicKey,
    nonce: u64,
    receiver_id: String,
    block_hash: [u8; 32],
    actions: Vec<Action>,
}

/// One contract call.
pub struct Call<'a> {
    pub contract: &'a str,
    pub method: &'a str,
    pub args: Vec<u8>,
    pub tgas: u64,
    /// In yoctoNEAR.
    pub deposit: u128,
}

impl<'a> Call<'a> {
    pub fn json(contract: &'a str, method: &'a str, args: Value) -> Self {
        Self {
            contract,
            method,
            args: args.to_string().into_bytes(),
            tgas: 300,
            deposit: 0,
        }
    }

    pub fn deposit(mut self, yocto: u128) -> Self {
        self.deposit = yocto;
        self
    }
}

/// What a transaction and all the calls it caused did.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub hash: String,
    /// The gas of the transaction and of every call it caused.
    pub gas: u64,
    pub value: Value,
    pub logs: Vec<String>,
}

/// The last nonce an account used, if known.
type Nonce = Arc<Mutex<Option<u64>>>;

/// Talks to one NEAR node. Every account it signs for has the same key: they are test
/// accounts on a private chain.
#[derive(Clone)]
pub struct Near {
    url: String,
    key: Arc<SigningKey>,
    /// The last nonce of each account. The lock is held until its transaction has run, since
    /// a later one that overtakes it makes its nonce invalid.
    nonces: Arc<Mutex<HashMap<String, Nonce>>>,
}

impl Near {
    pub fn new(url: &str, secret: [u8; 32]) -> Self {
        Self {
            url: url.to_owned(),
            key: Arc::new(SigningKey::from_bytes(&secret)),
            nonces: Arc::default(),
        }
    }

    /// A client that only reads.
    pub fn reader(url: &str) -> Self {
        Self::new(url, [1; 32])
    }

    fn rpc(&self, method: &str, params: Value) -> Res<Value> {
        let body = json!({ "jsonrpc": "2.0", "id": "1", "method": method, "params": params });
        let request = ureq::post(&self.url)
            .timeout(Duration::from_secs(60))
            .set("content-type", "application/json");
        let reply = match request.send_string(&body.to_string()) {
            Ok(response) | Err(ureq::Error::Status(_, response)) => {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut response.into_reader(), &mut text)
                    .map_err(|e| format!("NEAR {method}: {e}"))?;
                text
            }
            Err(e) => return Err(format!("the NEAR node does not answer: {e}")),
        };
        let mut reply: Value =
            serde_json::from_str(&reply).map_err(|e| format!("NEAR {method}: {e}"))?;
        if !reply["error"].is_null() {
            return Err(format!("NEAR {method}: {}", reply["error"]));
        }
        Ok(reply["result"].take())
    }

    fn public_key(&self) -> PublicKey {
        PublicKey(0, self.key.verifying_key().to_bytes())
    }

    pub fn height(&self) -> Res<u64> {
        self.rpc("status", json!([]))?["sync_info"]["latest_block_height"]
            .as_u64()
            .ok_or_else(|| "NEAR status has no height".to_owned())
    }

    /// Reads a view method's result.
    pub fn view<T: DeserializeOwned>(&self, contract: &str, method: &str, args: Value) -> Res<T> {
        let reply = self.rpc(
            "query",
            json!({
                "request_type": "call_function", "finality": "optimistic",
                "account_id": contract, "method_name": method,
                "args_base64": STANDARD.encode(args.to_string()),
            }),
        )?;
        if let Some(error) = reply["error"].as_str() {
            return Err(readable(error));
        }
        let bytes: Vec<u8> = serde_json::from_value(reply["result"].clone()).map_err(text)?;
        serde_json::from_slice(&bytes).map_err(|e| format!("{method}: {e}"))
    }

    fn send(&self, signer: &str, receiver: &str, actions: Vec<Action>) -> Res<Outcome> {
        let lock = {
            let mut nonces = self.nonces.lock().map_err(text)?;
            nonces.entry(signer.to_owned()).or_default().clone()
        };
        let mut last = lock.lock().map_err(text)?;
        let nonce = match *last {
            Some(nonce) => nonce,
            None => self.nonce(signer)?,
        } + 1;
        *last = Some(nonce);
        let tx = Transaction {
            signer_id: signer.to_owned(),
            public_key: self.public_key(),
            nonce,
            receiver_id: receiver.to_owned(),
            block_hash: [0; 32],
            actions,
        };
        let result = self.run(signer, &tx);
        if result.is_err() {
            *last = None;
        }
        outcome(&result?)
    }

    /// Sends a transaction until it has run.
    fn run(&self, signer: &str, tx: &Transaction) -> Res<Value> {
        let start = Instant::now();
        let mut hashes = vec![self.submit(tx.clone())?];
        while start.elapsed() < PATIENCE {
            for hash in hashes.iter().rev() {
                match self.wait(signer, hash) {
                    Err(error) if error.contains("TIMEOUT_ERROR") => {}
                    result => return result,
                }
            }
            // A busy node can lose a transaction, also one that was in a block it then gave up,
            // and it ignores that one if it comes again. Each version names a newer block. All
            // have the same nonce, so only one can ever run.
            if self.nonce(signer)? < tx.nonce {
                hashes.push(self.submit(tx.clone())?);
            }
        }
        Err("the NEAR node did not run the transaction in time".to_owned())
    }

    /// The last nonce that this account used, in the last final block. A busy node can still give
    /// up a newer one. An account created there gets another first nonce when it is created
    /// again, and then ignores a transaction that counts from the old one.
    fn nonce(&self, account: &str) -> Res<u64> {
        let key = bs58::encode(self.public_key().1).into_string();
        let query = json!({
            "request_type": "view_access_key", "finality": "final",
            "account_id": account, "public_key": format!("ed25519:{key}"),
        });
        let start = Instant::now();
        loop {
            match self.rpc("query", query.clone()) {
                Ok(key) => return key["nonce"].as_u64().ok_or("no access key".to_owned()),
                // The account may be too new.
                Err(error) if start.elapsed() > NEW_ACCOUNT => return Err(error),
                Err(_) => thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    /// Signs and sends a transaction without waiting for it. Returns its hash.
    fn submit(&self, mut tx: Transaction) -> Res<String> {
        let block = self.rpc("block", json!({ "finality": "optimistic" }))?;
        let block_hash = block["header"]["hash"].as_str().unwrap_or_default();
        let block_hash = bs58::decode(block_hash).into_vec().map_err(text)?;
        tx.block_hash = block_hash.try_into().map_err(text)?;
        let mut bytes = borsh::to_vec(&tx).map_err(text)?;
        let hash = Sha256::digest(&bytes);
        let signature = self.key.sign(&hash);
        bytes.push(0);
        bytes.extend(signature.to_bytes());
        self.rpc(
            "send_tx",
            json!({ "signed_tx_base64": STANDARD.encode(&bytes), "wait_until": "NONE" }),
        )?;
        Ok(bs58::encode(hash).into_string())
    }

    /// The result of a transaction in a final block, or an error if it has none after a few
    /// seconds.
    fn wait(&self, signer: &str, hash: &str) -> Res<Value> {
        self.rpc(
            "tx",
            json!({ "tx_hash": hash, "sender_account_id": signer, "wait_until": "EXECUTED" }),
        )
    }

    pub fn call(&self, signer: &str, call: Call) -> Res<Outcome> {
        let action = Action::FunctionCall {
            method: call.method.to_owned(),
            args: call.args,
            gas: call.tgas * TGAS,
            deposit: call.deposit,
        };
        self.send(signer, call.contract, vec![action])
            .map_err(|e| format!("{}: {e}", call.method))
    }

    /// Creates `account` under `parent` with this balance, and with `code` and a first call
    /// to it if given.
    pub fn create(
        &self,
        parent: &str,
        account: &str,
        balance: u128,
        code: Option<&[u8]>,
        init: Option<(&str, Value)>,
    ) -> Res<Outcome> {
        let access_key = AccessKey {
            nonce: 0,
            permission: Permission::FullAccess,
        };
        let mut actions = vec![
            Action::CreateAccount,
            Action::Transfer(balance),
            Action::AddKey(self.public_key(), access_key),
        ];
        actions.extend(code.map(|code| Action::DeployContract(code.to_vec())));
        actions.extend(init.map(|(method, args)| Action::FunctionCall {
            method: method.to_owned(),
            args: args.to_string().into_bytes(),
            gas: 100 * TGAS,
            deposit: 0,
        }));
        self.send(parent, account, actions)
            .map_err(|e| format!("creating {account}: {e}"))
    }
}

/// Fails if any call in the transaction failed, also one whose result nobody waited for.
fn outcome(reply: &Value) -> Res<Outcome> {
    let calls = reply["receipts_outcome"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut gas = 0;
    let mut logs = vec![];
    for call in calls.iter().chain([&reply["transaction_outcome"]]) {
        let outcome = &call["outcome"];
        let failure = &outcome["status"]["Failure"];
        if !failure.is_null() {
            return Err(readable(&failure.to_string()));
        }
        gas += outcome["gas_burnt"].as_u64().unwrap_or(0);
        let lines = outcome["logs"].as_array().cloned().unwrap_or_default();
        logs.extend(lines.iter().filter_map(|l| l.as_str().map(str::to_owned)));
    }
    let failure = &reply["status"]["Failure"];
    if !failure.is_null() {
        return Err(readable(&failure.to_string()));
    }
    let value = reply["status"]["SuccessValue"].as_str().unwrap_or_default();
    let value = STANDARD.decode(value).map_err(text)?;
    Ok(Outcome {
        hash: reply["transaction"]["hash"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        gas,
        value: serde_json::from_slice(&value).unwrap_or(Value::Null),
        logs,
    })
}

/// The contract's own message, without the engine's wrapping around it.
fn readable(error: &str) -> String {
    let Some((_, message)) = error.split_once("Smart contract panicked: ") else {
        return error.to_owned();
    };
    let end = message.find(['"', '\n']).unwrap_or(message.len());
    message[..end].trim_end_matches('\\').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_the_contracts_own_message() {
        let failure = json!({ "FunctionCallError": {
            "ExecutionError": "Smart contract panicked: Invalid amount",
        }});
        assert_eq!(readable(&failure.to_string()), "Invalid amount");
        assert_eq!(readable("{\"a\": 1}"), "{\"a\": 1}");
    }
}
