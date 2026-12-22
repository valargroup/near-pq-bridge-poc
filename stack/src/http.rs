//! JSON over HTTP on loopback, between the demo's own processes and to its web server.
use std::{io::Read, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tiny_http::{Header, Method, Response, Server};

use crate::{Res, text};

pub struct Request {
    pub get: bool,
    pub path: String,
    pub body: Value,
    /// The visitor's address, from the web server in front.
    pub client: String,
}

/// A status code and a JSON body, or raw text.
pub enum Reply {
    Json(u16, Value),
    Text(String),
}

impl From<Res<Value>> for Reply {
    fn from(result: Res<Value>) -> Self {
        match result {
            Ok(value) => Reply::Json(200, value),
            Err(error) => Reply::Json(400, json!({ "error": error })),
        }
    }
}

const MAX_BODY: u64 = 64 * 1024;

/// Answers requests on `address` with `threads` threads until the process stops.
pub fn serve(
    address: &str,
    threads: usize,
    handle: impl Fn(Request) -> Reply + Send + Sync + 'static,
) -> Res<()> {
    let server = Arc::new(Server::http(address).map_err(|e| format!("{address}: {e}"))?);
    let handle = Arc::new(handle);
    let workers: Vec<_> = (0..threads)
        .map(|_| {
            let (server, handle) = (server.clone(), handle.clone());
            std::thread::spawn(move || {
                while let Ok(mut request) = server.recv() {
                    let mut body = String::new();
                    let read = request.as_reader().take(MAX_BODY).read_to_string(&mut body);
                    let client = request
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("X-Forwarded-For"))
                        .map_or("local", |h| h.value.as_str())
                        .to_owned();
                    let parsed = Request {
                        get: *request.method() == Method::Get,
                        path: request.url().to_owned(),
                        body: serde_json::from_str(&body).unwrap_or(Value::Null),
                        client,
                    };
                    let reply = match read {
                        Ok(_) => handle(parsed),
                        Err(_) => Reply::Json(400, json!({ "error": "unreadable request" })),
                    };
                    let (status, kind, text) = match reply {
                        Reply::Json(status, value) => {
                            (status, "application/json", value.to_string())
                        }
                        Reply::Text(text) => (200, "text/plain", text),
                    };
                    let kind = Header::from_bytes("content-type", kind).expect("a valid header");
                    // The page is on another host. There are no cookies to protect.
                    let anyone = Header::from_bytes("access-control-allow-origin", "*")
                        .expect("a valid header");
                    let response = Response::from_string(text)
                        .with_status_code(status)
                        .with_header(kind)
                        .with_header(anyone);
                    // The visitor may have left.
                    let _ = request.respond(response);
                }
            })
        })
        .collect();
    workers.into_iter().try_for_each(|w| w.join().map_err(text))
}

/// Posts to another process of the demo. The error is that process's own message.
pub fn post(url: &str, body: &Value) -> Res<Value> {
    let request = ureq::post(url)
        // A signer may still be making the key it is asked for.
        .timeout(Duration::from_secs(120))
        .set("content-type", "application/json");
    let text = match request.send_string(&body.to_string()) {
        Ok(response) | Err(ureq::Error::Status(_, response)) => {
            response.into_string().map_err(|e| e.to_string())?
        }
        Err(_) => return Err("does not answer".to_owned()),
    };
    let value: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    match value["error"].as_str() {
        Some(error) => Err(error.to_owned()),
        None => Ok(value),
    }
}
