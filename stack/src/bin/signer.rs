//! One operator of the committee. It keeps its own Bonsai keys in memory and never sends
//! them anywhere. It signs a transaction only after reading from NEAR itself that the
//! bridge contract approved that exact transaction.
//!
//! Usage: signer PORT NEAR_URL TURN_FILE
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use near_pq_stack::{
    Res, approved,
    http::{Reply, Request, serve},
    near::Near,
    text, zec,
};
use serde_json::{Value, json};
use zcash_transparent::pq::bonsai::{KeyMode, SEED_BYTES, SigningKey};

/// The operator's part in one visitor's bridge.
struct Seat {
    bridge: String,
    /// One for each time the operator joined a committee.
    keys: Vec<SigningKey>,
    online: bool,
}

/// An operator can leave and join again this often in one session.
const MAX_KEYS: usize = 10;

/// How many keys an operator makes when it starts. Making one takes a server seconds of all its
/// processors, so it takes them back when a bridge has ended and gives them to a later one. No
/// two open bridges share a key. A key takes about 2 MB of memory.
const STOCK: usize = 64;

type Stock = Arc<Mutex<VecDeque<SigningKey>>>;

struct Signer {
    near: Near,
    stock: Stock,
    seats: Mutex<HashMap<String, Arc<Mutex<Seat>>>>,
}

impl Signer {
    fn handle(&self, request: &Request) -> Res<Value> {
        let session = request.body["session"].as_str().ok_or("no session")?;
        match request.path.as_str() {
            "/key" => {
                let bridge = request.body["bridge"].as_str().ok_or("no bridge")?;
                self.key(session, bridge, request.body["hurry"] == true)
            }
            "/power" => {
                let online = request.body["online"].as_bool().ok_or("no online")?;
                self.seat(session)?.lock().map_err(text)?.online = online;
                Ok(json!({}))
            }
            "/sign" => self.sign(session, &request.body),
            "/forget" => {
                let seat = self.seats.lock().map_err(text)?.remove(session);
                if let Some(seat) = seat {
                    let keys = std::mem::take(&mut seat.lock().map_err(text)?.keys);
                    let mut stock = self.stock.lock().map_err(text)?;
                    stock.extend(keys);
                    stock.truncate(STOCK);
                }
                Ok(json!({}))
            }
            _ => Err("unknown request".to_owned()),
        }
    }

    fn seat(&self, session: &str) -> Res<Arc<Mutex<Seat>>> {
        let seats = self.seats.lock().map_err(text)?;
        seats
            .get(session)
            .cloned()
            .ok_or("unknown session".to_owned())
    }

    /// Takes a key from the stock for this bridge and returns the public half. The operator keeps its
    /// older keys, since coins of an earlier committee may still need them. In a `hurry` it
    /// makes one if the stock is empty. Otherwise it says so at once, and the coordinator asks
    /// again: a request that waited here would keep others from being signed.
    fn key(&self, session: &str, bridge: &str, hurry: bool) -> Res<Value> {
        let ready = self.stock.lock().map_err(text)?.pop_front();
        let key = match ready {
            Some(key) => key,
            None if hurry => new_key()?,
            None => return Ok(json!({ "public_key": null })),
        };
        let public_key = hex::encode(key.public_key());
        let seat = {
            let mut seats = self.seats.lock().map_err(text)?;
            let new = || {
                Arc::new(Mutex::new(Seat {
                    bridge: bridge.to_owned(),
                    keys: vec![],
                    online: true,
                }))
            };
            seats.entry(session.to_owned()).or_insert_with(new).clone()
        };
        let mut seat = seat.lock().map_err(text)?;
        if seat.bridge != bridge {
            return Err("this session has another bridge".to_owned());
        }
        if seat.keys.len() == MAX_KEYS {
            return Err("too many keys".to_owned());
        }
        seat.keys.push(key);
        Ok(json!({ "public_key": public_key }))
    }

    /// Signs the transaction `txid` if the contract approved it. The request names the
    /// transaction only by its ID: what it does is read from the contract.
    fn sign(&self, session: &str, body: &Value) -> Res<Value> {
        let seat = self.seat(session)?;
        let seat = seat.lock().map_err(text)?;
        if !seat.online {
            return Err("offline".to_owned());
        }
        let txid = body["txid"].as_str().ok_or("no txid")?;
        let shared = body["shared"].as_bool().unwrap_or(false);
        let committees = approved::committees(&self.near, &seat.bridge)?;
        let approved = approved::read(&self.near, &seat.bridge, &committees, txid, shared)?;
        let epoch = approved.locks[0].epoch;
        if approved.locks.iter().any(|lock| lock.epoch != epoch) {
            return Err("coins of different committees in one transaction".to_owned());
        }
        let member = |key: &&SigningKey| committees[epoch].1.contains(&key.public_key());
        let key = seat.keys.iter().find(member);
        let key = key.ok_or("not a member of the committee that holds these coins")?;
        let signatures = approved
            .unsigned
            .digests()?
            .iter()
            .map(|digest| Ok(hex::encode(zec::sign(key, digest)?)))
            .collect::<Res<Vec<_>>>()?;
        Ok(json!({ "public_key": hex::encode(key.public_key()), "signatures": signatures }))
    }
}

fn new_key() -> Res<SigningKey> {
    let mut seed = [0; SEED_BYTES];
    getrandom::fill(&mut seed).map_err(text)?;
    // A custody key may sign 2^28 times.
    Ok(SigningKey::from_seed(KeyMode::Custody, &seed))
}

/// Fills the stock. A key uses every processor, so the signers of one machine take turns with
/// `turn`, a file they share. Otherwise they starve the nodes.
fn make_keys(stock: &Stock, turn: &File) -> Res<()> {
    // Everything else on the machine goes first. The threads that make a key inherit this.
    #[cfg(target_os = "linux")]
    unsafe {
        let normal = libc::sched_param { sched_priority: 0 };
        libc::sched_setscheduler(0, libc::SCHED_IDLE, &raw const normal);
    }
    for _ in 0..STOCK {
        turn.lock().map_err(text)?;
        let key = new_key();
        turn.unlock().map_err(text)?;
        stock.lock().map_err(text)?.push_back(key?);
        // Let another signer have the next turn, so that their stocks grow together.
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [port, near, turn] = args.as_slice() else {
        return Err("usage: signer PORT NEAR_URL TURN_FILE".to_owned());
    };
    let turn = File::create(turn).map_err(|e| format!("{turn}: {e}"))?;
    let stock = Stock::default();
    let filling = stock.clone();
    thread::spawn(move || {
        if let Err(error) = make_keys(&filling, &turn) {
            eprintln!("making keys: {error}");
        }
    });
    let signer = Signer {
        near: Near::reader(near),
        stock,
        seats: Mutex::default(),
    };
    serve(&format!("127.0.0.1:{port}"), 8, move |request| {
        Reply::from(signer.handle(&request))
    })
}
