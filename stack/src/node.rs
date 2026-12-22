//! JSON-RPC calls to the Zakura node.
use std::path::PathBuf;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::Res;

#[derive(Clone)]
pub struct Node {
    pub url: String,
    /// The node's cookie file, read again for every call since a restart replaces it.
    pub cookie: PathBuf,
}

impl Node {
    /// Calls `method`. The error is the node's own message.
    pub fn call(&self, method: &str, params: Value) -> Res<Value> {
        let cookie = std::fs::read_to_string(&self.cookie).map_err(|e| format!("cookie: {e}"))?;
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let request = ureq::post(&self.url)
            .timeout(std::time::Duration::from_secs(60))
            .set("content-type", "application/json")
            .set(
                "authorization",
                &format!("Basic {}", STANDARD.encode(cookie.trim())),
            );
        let text = match request.send_string(&body.to_string()) {
            Ok(response) | Err(ureq::Error::Status(_, response)) => {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut response.into_reader(), &mut text)
                    .map_err(|e| format!("{method}: {e}"))?;
                text
            }
            Err(e) => return Err(format!("the Zcash node does not answer: {e}")),
        };
        let mut reply: Value = serde_json::from_str(&text).map_err(|e| format!("{method}: {e}"))?;
        match reply["error"]["message"].as_str() {
            Some(message) => Err(message.to_owned()),
            None => Ok(reply["result"].take()),
        }
    }

    pub fn height(&self) -> Res<u32> {
        let height = self.call("getblockcount", json!([]))?;
        height
            .as_u64()
            .and_then(|h| u32::try_from(h).ok())
            .ok_or_else(|| "getblockcount returned no height".to_owned())
    }

    /// Mines `count` blocks and returns their hashes.
    pub fn mine(&self, count: u32) -> Res<Vec<String>> {
        let hashes = self.call("generate", json!([count]))?;
        serde_json::from_value(hashes).map_err(|e| e.to_string())
    }

    /// Sends a raw transaction and returns its ID.
    pub fn send(&self, tx: &[u8]) -> Res<String> {
        let txid = self.call("sendrawtransaction", json!([hex::encode(tx)]))?;
        Ok(txid.as_str().unwrap_or_default().to_owned())
    }
}
