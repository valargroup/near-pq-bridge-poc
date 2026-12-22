//! The demo's server: visitors' sessions over HTTP. It holds no keys of the bridge.
//!
//! Usage: coordinator CONFIG_FILE
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use near_pq_stack::{
    Res,
    chain::Chain,
    http::{Reply, Request, serve},
    near::Near,
    node::Node,
    session::{Session, World},
    text,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Config {
    listen: String,
    zcash_url: String,
    zcash_cookie: String,
    near_url: String,
    /// The NEAR node's own key file, whose account creates all others.
    near_key: String,
    signers: Vec<String>,
    /// The folder with the compiled contracts.
    contracts: String,
    max_sessions: usize,
    max_sessions_per_visitor: usize,
    idle_minutes: u64,
}

/// An open page asks about its session every five seconds, so after this long nobody has it open.
const UNWATCHED: Duration = Duration::from_secs(30);

/// How many bridges are set up in advance: enough for every place to be taken at the same moment.
const SPARES: usize = 20;

/// How many of them are set up at the same time. More would slow down the visitors.
const SPARES_AT_ONCE: usize = 4;

struct Server {
    world: Arc<World>,
    config: Config,
    /// Sessions by ID, with the visitor who started each.
    sessions: Mutex<Sessions>,
    /// Bridges set up in advance, so that a visitor does not wait for one.
    spares: Mutex<Vec<Arc<Session>>>,
}

impl Server {
    fn handle(&self, request: &Request) -> Reply {
        let parts: Vec<&str> = request.path.trim_matches('/').split('/').collect();
        match (request.get, parts.as_slice()) {
            (true, ["api", "status"]) => self.status().into(),
            (false, ["api", "sessions"]) => self.create(&request.client).into(),
            (true, ["api", "sessions", id]) => self.session(id).map(|s| s.view()).into(),
            (true, ["api", "sessions", id, "tx", txid]) => {
                self.session(id).and_then(|s| s.transaction(txid)).into()
            }
            (false, ["api", "sessions", id, "compare"])
                if request.client != "local" && request.body["count"].as_u64() > Some(10) =>
            {
                let _ = id;
                Err("visitors can compare up to 10 coins".to_owned()).into()
            }
            (false, ["api", "sessions", id, action]) => self
                .session(id)
                .and_then(|s| s.act(action, &request.body))
                .into(),
            _ => Reply::Json(404, json!({ "error": "not found" })),
        }
    }

    fn status(&self) -> Res<Value> {
        let spares = self.spares.lock().map_err(text)?;
        let prepared = spares.iter().filter(|spare| spare.is_ready()).count();
        drop(spares);
        Ok(json!({
            "ok": true,
            "prepared": prepared,
            "sessions": self.sessions.lock().map_err(text)?.len(),
            "max_sessions": self.config.max_sessions,
            "zcash_height": self.world.chain.node.height()?,
            "near_height": self.world.near.height()?,
        }))
    }

    fn session(&self, id: &str) -> Res<Arc<Session>> {
        let sessions = self.sessions.lock().map_err(text)?;
        let (_, session) = sessions
            .get(id)
            .ok_or("this session has ended; start a new one")?;
        *session.seen.lock().map_err(text)? = Instant::now();
        Ok(session.clone())
    }

    fn create(&self, client: &str) -> Res<Value> {
        let mut sessions = self.sessions.lock().map_err(text)?;
        let own = |sessions: &Sessions| sessions.values().filter(|(o, _)| o == client).count();
        if own(&sessions) >= self.config.max_sessions_per_visitor {
            free_place(&mut sessions, |owner| owner == client);
        }
        if own(&sessions) >= self.config.max_sessions_per_visitor {
            return Err(format!(
                "{} bridges are already open from your network; close the page of one, \
                 wait half a minute and try again",
                own(&sessions)
            ));
        }
        if sessions.len() >= self.config.max_sessions {
            free_place(&mut sessions, |_| true);
        }
        if sessions.len() >= self.config.max_sessions {
            return Err("every place in the demo is in use; try again in a minute".to_owned());
        }
        let session = self.take_spare()?;
        *session.seen.lock().map_err(text)? = Instant::now();
        let id = session.id.clone();
        sessions.insert(id.clone(), (client.to_owned(), session));
        Ok(json!({ "id": id }))
    }

    /// Takes a bridge that is ready, or else the one that is furthest along.
    fn take_spare(&self) -> Res<Arc<Session>> {
        let mut spares = self.spares.lock().map_err(text)?;
        let ready = spares.iter().position(|spare| spare.is_ready());
        match ready.or_else(|| spares.iter().position(|spare| spare.is_busy())) {
            Some(at) => Ok(spares.remove(at)),
            None => self.start(),
        }
    }

    /// Sets up more bridges if there are too few.
    fn prepare(&self) -> Res<()> {
        let mut spares = self.spares.lock().map_err(text)?;
        // One that failed gives its keys back.
        let failed = spares.extract_if(.., |spare| !spare.is_busy() && !spare.is_ready());
        for spare in failed {
            thread::spawn(move || spare.forget());
        }
        let mut busy = spares.iter().filter(|spare| spare.is_busy()).count();
        while spares.len() < SPARES && busy < SPARES_AT_ONCE {
            spares.push(self.start()?);
            busy += 1;
        }
        Ok(())
    }

    fn start(&self) -> Res<Arc<Session>> {
        let mut id = [0; 8];
        getrandom::fill(&mut id).map_err(text)?;
        Session::start(self.world.clone(), hex::encode(id))
    }

    /// Ends sessions nobody has looked at for a while.
    fn expire(&self) -> Res<()> {
        let idle = Duration::from_secs(self.config.idle_minutes * 60);
        let ended: Vec<Arc<Session>> = {
            let mut sessions = self.sessions.lock().map_err(text)?;
            let is_idle = |session: &Session| unseen(session) >= idle && !session.is_busy();
            let ids: Vec<String> = sessions
                .iter()
                .filter(|(_, (_, session))| is_idle(session))
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter()
                .filter_map(|id| Some(sessions.remove(id)?.1))
                .collect()
        };
        ended.iter().for_each(|session| session.forget());
        Ok(())
    }
}

type Sessions = HashMap<String, (String, Arc<Session>)>;

/// Ends the session of one of these visitors that nobody has looked at for the longest time. A
/// closed page does not end its session, so its place goes to the next one.
fn free_place(sessions: &mut Sessions, whose: impl Fn(&str) -> bool) {
    let unwatched = sessions
        .iter()
        .filter(|(_, (owner, session))| whose(owner) && !session.is_busy())
        .map(|(id, (_, session))| (unseen(session), id.clone()))
        .max()
        .filter(|(time, _)| *time >= UNWATCHED);
    if let Some((_, session)) = unwatched.and_then(|(_, id)| sessions.remove(&id)) {
        thread::spawn(move || session.forget());
    }
}

/// How long ago somebody last looked at a session.
fn unseen(session: &Session) -> Duration {
    session
        .seen
        .lock()
        .map_or(Duration::MAX, |seen| seen.elapsed())
}

/// Waits for a service that is still starting.
fn wait_for<T>(name: &str, mut ready: impl FnMut() -> Res<T>) -> Res<T> {
    let start = Instant::now();
    loop {
        match ready() {
            Ok(value) => return Ok(value),
            Err(error) if start.elapsed() > Duration::from_secs(120) => {
                return Err(format!("{name}: {error}"));
            }
            Err(_) => thread::sleep(Duration::from_millis(300)),
        }
    }
}

fn read(path: &str) -> Res<Vec<u8>> {
    std::fs::read(path).map_err(|e| format!("{path}: {e}"))
}

/// The account and secret key of the NEAR node.
fn near_key(path: &str) -> Res<(String, [u8; 32])> {
    let key: Value = serde_json::from_slice(&read(path)?).map_err(text)?;
    let account = key["account_id"]
        .as_str()
        .ok_or("no account_id")?
        .to_owned();
    let secret = key["secret_key"].as_str().unwrap_or_default();
    let secret = secret
        .strip_prefix("ed25519:")
        .ok_or("not an ed25519 key")?;
    let secret = bs58::decode(secret).into_vec().map_err(text)?;
    let seed = secret.get(..32).ok_or("the key is too short")?;
    Ok((account, seed.try_into().map_err(text)?))
}

fn main() -> Res<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: coordinator CONFIG_FILE")?;
    let config: Config = serde_json::from_slice(&read(&path)?).map_err(|e| e.to_string())?;
    let node = Node {
        url: config.zcash_url.clone(),
        cookie: config.zcash_cookie.clone().into(),
    };
    wait_for("the Zcash node", || node.height())?;
    let (root, secret) = wait_for("the NEAR key", || near_key(&config.near_key))?;
    let near = Near::new(&config.near_url, secret);
    wait_for("the NEAR node", || near.height())?;
    let code = |name: &str| read(&format!("{}/{name}.wasm", config.contracts));
    let light = format!("light-client.{root}");
    let chain = Chain::start(node, near.clone(), &light, &code("light_client")?, &root)?;
    let world = Arc::new(World {
        near,
        chain,
        signers: config.signers.clone(),
        bridge_code: code("bridge")?,
        token_code: code("nbtc")?,
        root,
        heavy: Mutex::new(()),
        keys: Mutex::new(()),
    });
    let listen = config.listen.clone();
    let server = Arc::new(Server {
        world,
        config,
        sessions: Mutex::default(),
        spares: Mutex::default(),
    });
    server.prepare()?;
    let builder = server.clone();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(1));
            if let Err(error) = builder.prepare() {
                eprintln!("setting up bridges: {error}");
            }
        }
    });
    let cleaner = server.clone();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(30));
            if let Err(error) = cleaner.expire() {
                eprintln!("ending idle sessions: {error}");
            }
        }
    });
    println!("ready on http://{listen}");
    serve(&listen, 16, move |request| server.handle(&request))
}
