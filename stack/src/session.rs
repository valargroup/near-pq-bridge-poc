//! One visitor's bridge: its own contracts, accounts and committee keys on the shared
//! chains. An operation runs on its own thread and records what it did step by step.
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use zcash_transparent::pq::bonsai::{KeyMode, SEED_BYTES, SigningKey};

use crate::{
    Res,
    approved::{self, Approved, Lock, amount},
    chain::{Chain, Mined},
    explain::{Names, explain},
    http::post,
    near::{Call, NEAR, Near, Outcome},
    text,
    zec::{self, Coin, Committee, Payment, Unsigned},
};

/// All operators. The first `MEMBERS` of them form the first committee.
pub const OPERATORS: usize = 20;
const MEMBERS: usize = 16;
const REQUIRED: usize = 11;
/// The people who can hold tokens.
const PEOPLE: [&str; 2] = ["alice", "bob"];

pub const ZEC: u64 = 100_000_000;
const MIN_DEPOSIT: u64 = ZEC / 10;
/// Less than one block's reward, so that mining keeps up with deposits.
const MAX_DEPOSIT: u64 = 2 * ZEC;
/// The operator's own deposit, which pays the network fees when the bridge moves its coins.
const FEE_FUND: u64 = ZEC / 4;
/// Covers what a call stores on NEAR. The contracts return what they do not need.
const STORAGE: u128 = NEAR / 10;
const CONFIRMATIONS: u32 = 2;
/// The value of each coin in the comparison of separate and shared signatures.
const COMPARED_COIN: u64 = 2_000_000;
/// The most coins to spend with separate signatures in one transaction. Zakura's nodes do
/// not relay a transaction of more than 320,000 bytes, and each coin takes 86,700.
const SEPARATE_PER_TX: usize = 3;
/// The most outputs in one transaction of the comparison, for NEAR's limit on log size.
const OUTPUTS_PER_TX: usize = 50;
/// How long a transaction waits for enough signers.
const PATIENCE: Duration = Duration::from_secs(15 * 60);
/// How long a new bridge waits for its keys when many start at once.
const KEY_PATIENCE: Duration = Duration::from_secs(25 * 60);
const MAX_OPERATIONS: usize = 60;
const MAX_ROTATIONS: usize = 8;

/// What every session shares.
pub struct World {
    pub near: Near,
    pub chain: Chain,
    /// The URL of each operator's process.
    pub signers: Vec<String>,
    pub bridge_code: Vec<u8>,
    pub token_code: Vec<u8>,
    /// The account that creates the others.
    pub root: String,
    /// Held during a comparison, the only operation with many large transactions.
    pub heavy: Mutex<()>,
    /// Held while a new bridge collects its keys, so that bridges waiting for keys get them
    /// one after another instead of each holding a part.
    pub keys: Mutex<()>,
}

/// One coin of the bridge.
#[derive(Clone)]
struct Held {
    txid: String,
    index: u32,
    value: u64,
    lock: Lock,
}

impl Held {
    fn outpoint(&self) -> String {
        format!("{}:{}", self.txid, self.index)
    }
}

struct Wallet {
    address: String,
    commitment: [u8; 32],
}

#[derive(Default)]
struct State {
    /// What the contracts last said, for the page.
    bridge: Value,
    /// Operators in the current committee, and who was in each earlier one.
    committees: Vec<Vec<usize>>,
    /// Every key an operator made, in hex, and the operator.
    owners: HashMap<String, usize>,
    online: Vec<bool>,
    operations: Vec<Value>,
    /// Full transactions by ID.
    transactions: BTreeMap<String, Value>,
    wallets: HashMap<String, Arc<Wallet>>,
}

pub struct Session {
    pub id: String,
    world: Arc<World>,
    account: String,
    bridge: String,
    token: String,
    state: Mutex<State>,
    busy: AtomicBool,
    pub seen: Mutex<Instant>,
}

/// What a visitor can ask for.
enum Action {
    Create,
    Deposit {
        person: String,
        value: u64,
        old_address: bool,
    },
    Gather,
    Withdraw {
        person: String,
        value: u64,
        shared: bool,
        first_try_ten: bool,
    },
    Steal,
    Rotate {
        out: Vec<usize>,
    },
    Compare {
        count: usize,
    },
}

impl Action {
    fn parse(name: &str, body: &Value) -> Res<Self> {
        let person = || {
            let person = body["person"].as_str().unwrap_or_default();
            PEOPLE
                .contains(&person)
                .then(|| person.to_owned())
                .ok_or("choose Alice or Bob".to_owned())
        };
        let flag = |name: &str| body[name].as_bool().unwrap_or(false);
        let value = || amount(&body["value"]);
        Ok(match name {
            "deposit" => {
                let value = value()?;
                if !(MIN_DEPOSIT..=MAX_DEPOSIT).contains(&value) {
                    return Err("deposit between 0.1 and 2 ZEC".to_owned());
                }
                let old_address = flag("old_address");
                Self::Deposit {
                    person: person()?,
                    value,
                    old_address,
                }
            }
            "gather" => Self::Gather,
            "withdraw" => Self::Withdraw {
                person: person()?,
                value: value()?,
                shared: body["shared"].as_bool().unwrap_or(true),
                first_try_ten: flag("first_try_ten"),
            },
            "steal" => Self::Steal,
            "rotate" => {
                let out: Vec<usize> =
                    serde_json::from_value(body["out"].clone()).map_err(|_| "choose who leaves")?;
                Self::Rotate { out }
            }
            "compare" => {
                let count = body["count"].as_u64().unwrap_or(10) as usize;
                if !(2..=100).contains(&count) {
                    return Err("compare 2 to 100 coins".to_owned());
                }
                Self::Compare { count }
            }
            _ => return Err("unknown action".to_owned()),
        })
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Deposit { .. } => "deposit",
            Self::Gather => "gather",
            Self::Withdraw {
                first_try_ten: false,
                ..
            } => "withdraw",
            Self::Withdraw { .. } => "ten",
            Self::Steal => "steal",
            Self::Rotate { .. } => "rotate",
            Self::Compare { .. } => "compare",
        }
    }
}

/// A running operation, as the page shows it.
struct Progress<'a> {
    session: &'a Session,
    index: usize,
}

impl Progress<'_> {
    fn update(&self, change: impl FnOnce(&mut Value)) {
        change(&mut self.session.state().operations[self.index]);
    }

    /// Starts a step. The one before it is done.
    fn step(&self, text: &str) {
        self.update(|op| {
            let steps = op["steps"].as_array_mut().expect("steps are a list");
            if let Some(last) = steps.last_mut() {
                last["done"] = true.into();
            }
            steps.push(json!({ "text": text, "done": false }));
        });
    }

    /// Adds to the current step what came out of it.
    fn detail(&self, detail: Value) {
        self.update(|op| {
            let steps = op["steps"].as_array_mut().expect("steps are a list");
            if let (Some(step), Value::Object(detail)) = (steps.last_mut(), detail) {
                step.as_object_mut()
                    .expect("a step is an object")
                    .extend(detail);
            }
        });
    }

    fn near(&self, outcome: &Outcome) {
        self.detail(json!({ "near_tx": outcome.hash, "gas": outcome.gas }));
    }

    fn set(&self, name: &str, value: Value) {
        self.update(|op| op[name] = value);
    }
}

/// A transaction the committee signed and the network mined.
struct Settled {
    bytes: usize,
    fee: u64,
    signatures: usize,
    signing: Duration,
}

impl Session {
    /// Sets up a new bridge in the background.
    pub fn start(world: Arc<World>, id: String) -> Res<Arc<Self>> {
        let account = format!("{id}.{}", world.root);
        let session = Arc::new(Self {
            bridge: format!("bridge.{account}"),
            token: format!("token.{account}"),
            account,
            id,
            state: Mutex::new(State {
                online: vec![true; world.signers.len()],
                ..State::default()
            }),
            world,
            busy: AtomicBool::new(false),
            seen: Mutex::new(Instant::now()),
        });
        session.run(Action::Create)?;
        Ok(session)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether the bridge was set up without an error.
    pub fn is_ready(&self) -> bool {
        self.state().operations[0]["status"] == "done"
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    /// Starts `name` unless another operation is running.
    pub fn act(self: &Arc<Self>, name: &str, body: &Value) -> Res<Value> {
        if name == "power" {
            return self.power(body);
        }
        self.run(Action::parse(name, body)?)
    }

    fn run(self: &Arc<Self>, action: Action) -> Res<Value> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err("wait for the current operation to finish".to_owned());
        }
        let index = {
            let mut state = self.state();
            if state.operations.len() >= MAX_OPERATIONS {
                self.busy.store(false, Ordering::SeqCst);
                return Err("this session has reached its limit; start a new one".to_owned());
            }
            state.operations.push(json!({
                "kind": action.kind(), "status": "running", "steps": [],
            }));
            state.operations.len() - 1
        };
        let session = self.clone();
        thread::spawn(move || {
            let progress = Progress {
                session: &session,
                index,
            };
            let work = std::panic::AssertUnwindSafe(|| session.perform(action, &progress));
            let result = std::panic::catch_unwind(work)
                .unwrap_or_else(|_| Err("the demo server failed at this step".to_owned()));
            // Also after a failure, since the steps before it took effect.
            let refreshed = session.refresh();
            progress.update(|op| match result.and(refreshed) {
                Ok(()) => {
                    op["status"] = "done".into();
                    if let Some(last) = op["steps"].as_array_mut().and_then(|s| s.last_mut()) {
                        last["done"] = true.into();
                    }
                }
                Err(error) => {
                    op["status"] = "failed".into();
                    op["error"] = error.into();
                }
            });
            session.busy.store(false, Ordering::SeqCst);
        });
        Ok(json!({ "operation": index }))
    }

    fn perform(&self, action: Action, progress: &Progress) -> Res<()> {
        match action {
            Action::Create => self.create(progress),
            Action::Deposit {
                person,
                value,
                old_address,
            } => self.deposit(
                progress,
                &format!("{person}.{}", self.account),
                value,
                old_address,
            ),
            Action::Gather => self.gather(progress),
            Action::Withdraw {
                person,
                value,
                shared,
                first_try_ten,
            } => self.withdraw(progress, &person, value, shared, first_try_ten),
            Action::Steal => self.steal(progress),
            Action::Rotate { out } => self.rotate(progress, &out),
            Action::Compare { count } => self.compare(progress, count),
        }
    }

    /// Everything the page shows.
    pub fn view(&self) -> Value {
        let state = self.state();
        let committee = state.committees.last().cloned().unwrap_or_default();
        json!({
            "id": self.id,
            "busy": self.is_busy(),
            "required": REQUIRED,
            "bridge": state.bridge,
            "committee": committee,
            "committees": state.committees,
            "online": state.online,
            "operations": state.operations,
            "zcash_height": self.world.chain.height(),
            "accounts": { "bridge": self.bridge, "token": self.token },
            "transactions": state.transactions.values().map(|tx| {
                let mut tx = tx.clone();
                if let Some(fields) = tx.as_object_mut() {
                    fields.remove("hex");
                }
                tx
            }).collect::<Vec<_>>(),
        })
    }

    /// One transaction, with its bytes and what they mean.
    pub fn transaction(&self, txid: &str) -> Res<Value> {
        let mut tx = {
            let state = self.state();
            let tx = state.transactions.get(txid);
            tx.cloned().ok_or("unknown transaction")?
        };
        let bytes = hex::decode(tx["hex"].as_str().unwrap_or_default()).map_err(text)?;
        tx["decoded"] = explain(&bytes, &self.names()?)?;
        Ok(tx)
    }

    /// The addresses, keys and coins of this session, as the page calls them.
    fn names(&self) -> Res<Names> {
        let mut names = Names::default();
        let committees = self.committees()?;
        for (index, (committee, _)) in committees.iter().enumerate() {
            let of = match committees.len() {
                1 => String::new(),
                _ => format!(" of committee {}", index + 1),
            };
            let vault = committee.commitment(None);
            names.places.insert(vault, format!("the vault{of}"));
            for (account, owner) in [
                (self.account.clone(), "the operator's"),
                (format!("alice.{}", self.account), "Alice's"),
                (format!("bob.{}", self.account), "Bob's"),
            ] {
                let message = json!({ "recipient_id": account }).to_string();
                let tag = zec::deposit_tag(message.as_bytes());
                let place = format!("{owner} deposit address{of}");
                names.places.insert(committee.commitment(Some(&tag)), place);
            }
        }
        let state = self.state();
        for (person, wallet) in &state.wallets {
            let name = if person == "alice" { "Alice" } else { "Bob" };
            let place = format!("{name}'s own Zcash wallet");
            names.places.insert(wallet.commitment, place);
        }
        names.operators.clone_from(&state.owners);
        for tx in state.transactions.values() {
            let bytes = hex::decode(tx["hex"].as_str().unwrap_or_default()).map_err(text)?;
            names.learn(&bytes)?;
        }
        Ok(names)
    }

    /// Makes every operator end its part in this session. They use its keys again later.
    pub fn forget(&self) {
        for signer in &self.world.signers {
            let _ = post(&format!("{signer}/forget"), &json!({ "session": self.id }));
        }
    }

    /// Switches an operator off or on. This works while a transaction waits for signers.
    fn power(&self, body: &Value) -> Res<Value> {
        let online = body["online"].as_bool().ok_or("say whether it is online")?;
        let operators: Vec<usize> = serde_json::from_value(body["operators"].clone())
            .map_err(|_| "choose the operators")?;
        for operator in operators {
            let url = self.world.signers.get(operator).ok_or("unknown operator")?;
            post(
                &format!("{url}/power"),
                &json!({ "session": self.id, "online": online }),
            )?;
            self.state().online[operator] = online;
        }
        Ok(json!({}))
    }

    fn call(&self, contract: &str, method: &str, args: Value, deposit: u128) -> Res<Outcome> {
        let call = Call::json(contract, method, args).deposit(deposit);
        self.world.near.call(&self.account, call)
    }

    fn create(&self, progress: &Progress) -> Res<()> {
        let world = &self.world;
        let near = &world.near;
        progress.step("Creating your bridge on NEAR, with a Bonsai key from each of 16 signers");
        near.create(&world.root, &self.account, 100 * NEAR, None, None)?;
        let members: Vec<usize> = (0..MEMBERS).collect();
        let keys = thread::scope(|scope| -> Res<Vec<String>> {
            let config = ("new", json!({ "config": self.config() }));
            let token = json!({
                "controller": self.account, "bridge_id": self.bridge, "name": "Demo ZEC",
                "symbol": "dZEC", "icon": null, "decimals": 8,
            });
            let create = |name: String, balance: u128, code, init| {
                near.create(&self.account, &name, balance * NEAR, code, init)
            };
            let bridge = scope.spawn(move || {
                create(
                    self.bridge.clone(),
                    40,
                    Some(&world.bridge_code[..]),
                    Some(config),
                )
            });
            let mut others = vec![scope.spawn(move || {
                create(
                    self.token.clone(),
                    10,
                    Some(&world.token_code[..]),
                    Some(("new", token)),
                )
            })];
            for person in PEOPLE {
                let name = format!("{person}.{}", self.account);
                others.push(scope.spawn(move || create(name, 1, None, None)));
            }
            let keys = self.stocked_keys(progress, &members)?;
            for other in others {
                other.join().map_err(text)??;
            }
            progress.near(&bridge.join().map_err(text)??);
            Ok(keys)
        })?;
        // An account must be known to the token contract before it can receive tokens.
        let people = PEOPLE.map(|person| format!("{person}.{}", self.account));
        for account in people.iter().chain([&self.account]) {
            let args = json!({ "account_id": account, "registration_only": true });
            self.call(&self.token, "storage_deposit", args, STORAGE)?;
        }
        let role = json!({ "role": "UnrestrictedRelayer", "account_id": self.account });
        self.call(&self.bridge, "acl_grant_role", role, 0)?;

        progress.step("The bridge contract records the committee and its vault address");
        let outcome = self.install(&keys, members)?;
        progress.near(&outcome);
        for person in PEOPLE {
            self.wallet(person)?;
        }
        self.fund_fees(progress, FEE_FUND, FEE_FUND)
    }

    /// The operator deposits `value` of its own ZEC and gives `fees` of the tokens to the
    /// bridge, which pays the network fees of its own transactions from them.
    fn fund_fees(&self, progress: &Progress, value: u64, fees: u64) -> Res<()> {
        self.deposit(progress, &self.account, value, false)?;
        progress.step("The operator gives these tokens to the bridge to pay network fees");
        let args = json!({
            "receiver_id": self.bridge, "amount": fees.to_string(), "msg": "\"DepositProtocolFee\"",
        });
        progress.near(&self.call(&self.token, "ft_transfer_call", args, 1)?);
        Ok(())
    }

    /// NEAR's own settings, with limits and fees that fit test coins and Bonsai signatures.
    fn config(&self) -> Value {
        let most = u32::MAX;
        let no_fee = json!({ "fee_min": "0", "fee_rate": 0, "protocol_fee_rate": 0 });
        json!({
            "chain": "ZcashTestnet",
            "btc_light_client_account_id": self.world.chain.light,
            "nbtc_account_id": self.token,
            // ECDSA custody is not used, so nothing is ever sent to this account.
            "chain_signatures_account_id": self.world.root,
            "confirmations_strategy": { (u64::MAX.to_string()): CONFIRMATIONS },
            "confirmations_delta": 0,
            "extra_msg_confirmations_delta": 0,
            // NEAR's Zcash bridge takes no fee from a deposit. The demo takes none at all.
            "deposit_bridge_fee": no_fee,
            "withdraw_bridge_fee": no_fee,
            "min_deposit_amount": MIN_DEPOSIT.to_string(),
            "min_withdraw_amount": "1000000",
            "min_change_amount": "0",
            "max_change_amount": u64::MAX.to_string(),
            "min_btc_gas_fee": "10000",
            "max_btc_gas_fee": ZEC.to_string(),
            "max_withdrawal_input_number": 20,
            "max_change_number": 1,
            "max_active_utxo_management_input_number": 255,
            "max_active_utxo_management_output_number": 255,
            "active_management_lower_limit": 0,
            "active_management_upper_limit": most,
            "passive_management_lower_limit": 0,
            "passive_management_upper_limit": most,
            "rbf_num_limit": 0,
            "max_btc_tx_pending_sec": 86_400,
            "unhealthy_utxo_amount": 1_000,
            "refund_timelock_sec": 172_800,
            "unsafe_refund_timelock_sec": 1_209_600,
            "expiry_height_gap": 5_000,
        })
    }

    /// Asks these operators for new keys, at the same time. In a `hurry` they make a key if
    /// none is ready. Otherwise the reply names those that have none.
    fn new_keys(&self, operators: &[usize], hurry: bool) -> Res<(Vec<String>, Vec<usize>)> {
        let body = json!({ "session": self.id, "bridge": self.bridge, "hurry": hurry });
        let replies = self.ask(operators, "/key", &body);
        let (mut keys, mut without) = (vec![], vec![]);
        for (operator, reply) in replies {
            let reply = reply.map_err(|e| format!("signer {}: {e}", operator + 1))?;
            match reply["public_key"].as_str() {
                Some(key) => {
                    self.state().owners.insert(key.to_owned(), operator);
                    keys.push(key.to_owned());
                }
                None => without.push(operator),
            }
        }
        Ok((keys, without))
    }

    /// One key from each of these operators, which make them ahead of time. When many bridges
    /// start at once the keys run out, and this waits for new ones.
    fn stocked_keys(&self, progress: &Progress, operators: &[usize]) -> Res<Vec<String>> {
        let _turn = self
            .world
            .keys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let start = Instant::now();
        let mut keys = vec![];
        let mut missing = operators.to_vec();
        loop {
            let (new, without) = self.new_keys(&missing, false)?;
            keys.extend(new);
            if without.is_empty() {
                return Ok(keys);
            }
            if start.elapsed() > KEY_PATIENCE {
                return Err("the signers are too busy to make keys; try again later".to_owned());
            }
            missing = without;
            progress.detail(json!({
                "note": "Many bridges are starting, so the signers are still making keys for yours",
            }));
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// Sends the same request to several operators at the same time.
    fn ask(&self, operators: &[usize], path: &str, body: &Value) -> Vec<(usize, Res<Value>)> {
        thread::scope(|scope| {
            let asked: Vec<_> = operators
                .iter()
                .map(|&operator| {
                    let url = format!("{}{path}", self.world.signers[operator]);
                    (operator, scope.spawn(move || post(&url, body)))
                })
                .collect();
            let reply = |t: thread::ScopedJoinHandle<_>| t.join().unwrap_or_else(|e| Err(text(e)));
            asked
                .into_iter()
                .map(|(operator, t)| (operator, reply(t)))
                .collect()
        })
    }

    /// Hands custody to the committee with these keys.
    fn install(&self, keys: &[String], members: Vec<usize>) -> Res<Outcome> {
        let mut keys = keys.to_vec();
        keys.sort_unstable();
        let args = json!({ "required": REQUIRED, "public_keys": keys });
        let outcome = self.call(&self.bridge, "rotate_committee", args, 0)?;
        self.state().committees.push(members);
        Ok(outcome)
    }

    /// A Zcash wallet with one Bonsai key, outside the bridge, to withdraw to.
    fn wallet(&self, person: &str) -> Res<Arc<Wallet>> {
        if let Some(wallet) = self.state().wallets.get(person) {
            return Ok(wallet.clone());
        }
        let mut seed = [0; SEED_BYTES];
        getrandom::fill(&mut seed).map_err(text)?;
        let key = SigningKey::from_seed(KeyMode::Regular, &seed).public_key();
        let commitment = zec::single_key(&key)?;
        let wallet = Arc::new(Wallet {
            address: zec::address(commitment)?,
            commitment,
        });
        self.state()
            .wallets
            .insert(person.to_owned(), wallet.clone());
        Ok(wallet)
    }

    fn committees(&self) -> Res<Vec<(Committee, Vec<[u8; 40]>)>> {
        approved::committees(&self.world.near, &self.bridge)
    }

    /// The coins the contract can spend now.
    fn coins(&self) -> Res<Vec<Held>> {
        let args = json!({ "from_index": 0, "limit": 1_000 });
        let coins: BTreeMap<String, Value> =
            self.world
                .near
                .view(&self.bridge, "get_utxos_paged", args)?;
        coins
            .iter()
            .map(|(key, coin)| {
                let (txid, index) = key.split_once('@').ok_or("not a coin")?;
                Ok(Held {
                    txid: txid.to_owned(),
                    index: index.parse().map_err(text)?,
                    value: amount(&coin["balance"])?,
                    lock: Lock::parse(coin["path"].as_str().unwrap_or_default())?,
                })
            })
            .collect()
    }

    /// Reads the contracts again for the page.
    fn refresh(&self) -> Res<()> {
        let near = &self.world.near;
        let coins = self.coins()?;
        let pending: BTreeMap<String, Value> = near.view(
            &self.bridge,
            "get_btc_pending_infos_paged",
            json!({ "from_index": 0, "limit": 100 }),
        )?;
        let mut in_flight = 0;
        for info in pending.values() {
            for coin in info["vutxos"].as_array().into_iter().flatten() {
                in_flight += amount(&coin["Current"]["balance"])?;
            }
        }
        let issued: Value = near.view(&self.token, "ft_total_supply", json!({}))?;
        let balance = |account: &str| -> Res<u64> {
            let account = json!({ "account_id": account });
            amount(&near.view(&self.token, "ft_balance_of", account)?)
        };
        let metadata: Value = near.view(&self.bridge, "get_metadata", json!({}))?;
        let mut people = json!({});
        for person in PEOPLE {
            let account = format!("{person}.{}", self.account);
            let wallet = self.wallet(person)?;
            people[person] = json!({
                "account": account, "tokens": balance(&account)?, "wallet": wallet.address,
            });
        }
        let epochs: Value = near.view(&self.bridge, "get_committees", json!({}))?;
        let bridge = json!({
            "coins": coins.iter().map(|coin| json!({
                "txid": coin.txid, "index": coin.index, "value": coin.value,
                "epoch": coin.lock.epoch, "deposit": coin.lock.tag.is_some(),
            })).collect::<Vec<_>>(),
            "held": coins.iter().map(|coin| coin.value).sum::<u64>() + in_flight,
            "issued": amount(&issued)?,
            "fees": amount(&metadata["cur_available_protocol_fee"])?,
            "people": people,
            "epochs": epochs,
        });
        self.state().bridge = bridge;
        Ok(())
    }

    /// Pays `value` test ZEC to the deposit address of `account` and claims the tokens.
    fn deposit(&self, progress: &Progress, account: &str, value: u64, old: bool) -> Res<()> {
        let world = &self.world;
        progress.step("The bridge contract gives this account its own deposit address");
        let message = json!({ "recipient_id": account });
        let args = json!({ "deposit_msg": message });
        let mut address: String =
            world
                .near
                .view(&self.bridge, "get_user_deposit_address", args)?;
        // Anyone can compute the same address from public data.
        let tag = zec::deposit_tag(message.to_string().as_bytes());
        let committees = self.committees()?;
        let current = committees.last().ok_or("there is no committee yet")?;
        if zec::address(current.0.commitment(Some(&tag)))? != address {
            return Err("the contract's address differs from the one computed here".to_owned());
        }
        let mut commitment = current.0.commitment(Some(&tag));
        if old {
            let [.., previous, _] = committees.as_slice() else {
                return Err("there is no earlier committee yet".to_owned());
            };
            commitment = previous.0.commitment(Some(&tag));
            address = zec::address(commitment)?;
            progress.step("Using the address from before the last rotation instead");
        }
        progress.detail(json!({ "address": address }));

        progress.step("Sending test ZEC to that address on Zcash");
        let (txid, bytes) = world.chain.pay(&[Payment { value, commitment }])?;
        progress.detail(json!({ "zcash_tx": txid }));
        let mined = self.settle(progress, &txid)?;
        let title = if account == self.account {
            "Budget for network fees"
        } else {
            "Deposit"
        };
        self.record(&txid, title, &bytes, &mined, json!({ "value": value }));

        progress.step("NEAR's light client checks the deposit and the contract issues tokens");
        let args = json!({
            "deposit_msg": message,
            "tx_bytes": base64(&bytes),
            "vout": 1,
            "proof": world.chain.proof(&txid, &mined)?,
        });
        let outcome = self.call(&self.bridge, "verify_deposit_v2", args, STORAGE)?;
        progress.near(&outcome);
        self.annotate(&txid, &outcome);
        Ok(())
    }

    fn settle(&self, progress: &Progress, txid: &str) -> Res<Mined> {
        progress.step("Waiting for two Zcash blocks, which are relayed to NEAR");
        let mined = self.world.chain.confirm(txid, CONFIRMATIONS)?;
        progress.detail(json!({ "block": mined.height }));
        Ok(mined)
    }

    /// Keeps a mined transaction for the page to show.
    fn record(&self, txid: &str, title: &str, bytes: &[u8], mined: &Mined, more: Value) {
        let mut tx = json!({
            "txid": txid, "title": title, "bytes": bytes.len(), "block": mined.height,
            "hex": hex::encode(bytes),
        });
        if let (Some(tx), Value::Object(more)) = (tx.as_object_mut(), more) {
            tx.extend(more);
        }
        self.state().transactions.insert(txid.to_owned(), tx);
    }

    /// Adds the NEAR transaction that confirmed a Zcash one.
    fn annotate(&self, txid: &str, outcome: &Outcome) {
        if let Some(tx) = self.state().transactions.get_mut(txid) {
            tx["near_tx"] = outcome.hash.clone().into();
            tx["gas"] = outcome.gas.into();
        }
    }

    fn vault(&self) -> Res<[u8; 32]> {
        let committees = self.committees()?;
        Ok(committees
            .last()
            .ok_or("there is no committee yet")?
            .0
            .commitment(None))
    }

    /// The fee for spending `coins`, which can share signatures if they are at one address.
    fn fee(&self, coins: &[Held], outputs: usize, shared: bool) -> Res<u64> {
        let committees = self.committees()?;
        let length = |coin: &Held| {
            let (committee, _) = &committees[coin.lock.epoch];
            committee.input_script_len(coin.lock.tag.as_ref())
        };
        let longest = coins
            .iter()
            .map(length)
            .max()
            .ok_or("there are no coins to spend")?;
        zec::fee(coins.len(), longest, outputs, shared)
    }

    /// Asks the contract to approve moving `coins` to the current vault in `values`.
    /// Returns the ID of the transaction to sign.
    fn approve_move(&self, progress: &Progress, coins: &[Held], values: &[u64]) -> Res<String> {
        let vault = zec::output_script(&self.vault()?);
        let output: Vec<Value> = values
            .iter()
            .map(|value| json!({ "value": value, "script_pubkey": vault }))
            .collect();
        let input: Vec<String> = coins.iter().map(Held::outpoint).collect();
        let args = json!({ "input": input, "output": output });
        let outcome = self.call(&self.bridge, "active_utxo_management", args, 1)?;
        progress.near(&outcome);
        approved_id(&outcome)
    }

    /// Moves every coin that is not in the current vault there.
    fn gather(&self, progress: &Progress) -> Res<()> {
        let current = self.state().committees.len() - 1;
        let coins = self.coins()?;
        let mut moved = false;
        for epoch in 0..=current {
            let outside = |coin: &&Held| {
                coin.lock.epoch == epoch && (epoch != current || coin.lock.tag.is_some())
            };
            let coins: Vec<Held> = coins.iter().filter(outside).cloned().collect();
            let per_tx = if can_share(&coins) {
                coins.len()
            } else {
                SEPARATE_PER_TX
            };
            for coins in coins.chunks(per_tx.max(1)) {
                moved = true;
                let shared = can_share(coins);
                let fee = self.fee(coins, 1, shared)?;
                self.afford(fee)?;
                progress.step("The bridge contract approves moving the coins into the vault");
                let total: u64 = coins.iter().map(|coin| coin.value).sum();
                let txid = self.approve_move(progress, coins, &[total - fee])?;
                self.sign_and_settle(progress, "Move into the vault", &txid, shared, false)?;
            }
        }
        if moved {
            Ok(())
        } else {
            Err("every coin is already in the vault".to_owned())
        }
    }

    /// Checks that the bridge can pay the network fee of a move.
    fn afford(&self, fee: u64) -> Res<()> {
        let metadata: Value = self
            .world
            .near
            .view(&self.bridge, "get_metadata", json!({}))?;
        if amount(&metadata["cur_available_protocol_fee"])? < fee {
            return Err(
                "this bridge has used up its budget for network fees; start a new session"
                    .to_owned(),
            );
        }
        Ok(())
    }

    fn withdraw(
        &self,
        progress: &Progress,
        person: &str,
        value: u64,
        shared: bool,
        first_try_ten: bool,
    ) -> Res<()> {
        let coins = pick(&self.coins()?, value)?;
        let shared = shared && can_share(&coins);
        if !shared && coins.len() > SEPARATE_PER_TX {
            return Err(format!(
                "this needs {} coins, and separate signatures for more than {SEPARATE_PER_TX} are \
                 too large for one transaction; move the coins into the vault first",
                coins.len()
            ));
        }
        let total: u64 = coins.iter().map(|coin| coin.value).sum();
        let change = total - value;
        let outputs = if change > 0 { 2 } else { 1 };
        let fee = self.fee(&coins, outputs, shared)?;
        if value <= fee + 10_000 {
            return Err(format!(
                "withdraw more than the network fee of {} ZEC",
                zec(fee)
            ));
        }
        let wallet = self.wallet(person)?;
        let pay = |value: u64, commitment: &[u8; 32]| json!({ "value": value, "script_pubkey": zec::output_script(commitment) });
        let mut output = vec![pay(value - fee, &wallet.commitment)];
        if change > 0 {
            output.push(pay(change, &self.vault()?));
        }
        progress.step("The bridge contract takes the tokens and approves one exact payment");
        let input: Vec<String> = coins.iter().map(Held::outpoint).collect();
        let request = json!({ "Withdraw": {
            "target_btc_address": wallet.address, "input": input, "output": output,
            "max_gas_fee": fee.to_string(),
        }});
        let account = format!("{person}.{}", self.account);
        let args = json!({
            "receiver_id": self.bridge, "amount": value.to_string(), "msg": request.to_string(),
        });
        let call = Call::json(&self.token, "ft_transfer_call", args).deposit(1);
        let outcome = self.world.near.call(&account, call)?;
        progress.near(&outcome);
        let txid = approved_id(&outcome)?;
        self.sign_and_settle(progress, "Withdrawal", &txid, shared, first_try_ten)?;
        Ok(())
    }

    /// Collects signatures for an approved transaction, sends it, waits for its blocks and
    /// proves it to the contract.
    fn sign_and_settle(
        &self,
        progress: &Progress,
        title: &str,
        txid: &str,
        shared: bool,
        first_try_ten: bool,
    ) -> Res<Settled> {
        let committees = self.committees()?;
        let approved = approved::read(&self.world.near, &self.bridge, &committees, txid, shared)?;
        let epoch = approved.locks[0].epoch;
        let committee = &committees[epoch].0;
        let start = Instant::now();
        progress.step(if approved.locks.len() == 1 {
            "Signers read the approval from NEAR and sign"
        } else if shared {
            "Signers read the approval from NEAR and sign once for all coins"
        } else {
            "Signers read the approval from NEAR and sign for every coin"
        });
        progress.detail(json!({ "zcash_tx": txid }));
        let mut signatures = Signatures::new(self, progress, txid, shared, epoch);
        if first_try_ten {
            signatures.collect(REQUIRED - 1)?;
            progress.step("Sending it to the Zcash node with only ten signatures");
            let short = assemble(&approved, committee, &signatures.have)?;
            match self.world.chain.node.send(&zec::encode(&short)?) {
                Ok(_) => return Err("the node accepted ten signatures".to_owned()),
                Err(refusal) => progress.detail(json!({ "refused": refusal })),
            }
            progress.step("Asking one more signer");
        }
        signatures.collect(REQUIRED)?;
        let signing = start.elapsed();
        let tx = assemble(&approved, committee, &signatures.have)?;
        approved.unsigned.check(&tx)?;
        let bytes = zec::encode(&tx)?;

        progress.step("The Zcash node checks the signatures and accepts the transaction");
        self.world.chain.node.send(&bytes)?;
        let made = REQUIRED * approved.unsigned.digests()?.len();
        progress.detail(json!({
            "zcash_tx": txid, "bytes": bytes.len(), "fee": approved.fee, "signatures": made,
        }));
        let mined = self.settle(progress, txid)?;
        let more = json!({
            "fee": approved.fee, "inputs": approved.locks.len(), "signatures": made,
            "shared": shared,
        });
        self.record(txid, title, &bytes, &mined, more);

        progress.step("NEAR's light client confirms the payment and the contract closes it");
        let args = json!({ "tx_id": txid, "proof": self.world.chain.proof(txid, &mined)? });
        let outcome = self.call(&self.bridge, "verify_withdraw_v2", args, 0)?;
        progress.near(&outcome);
        self.annotate(txid, &outcome);
        Ok(Settled {
            bytes: bytes.len(),
            fee: approved.fee,
            signatures: made,
            signing,
        })
    }

    /// A coordinator that was taken over asks for a payment to itself.
    fn steal(&self, progress: &Progress) -> Res<()> {
        progress.step("A hacked coordinator writes a payment of the vault's coins to itself");
        let coins = self.coins()?;
        let committees = self.committees()?;
        let current = committees.len() - 1;
        let coins: Vec<Coin> = coins
            .iter()
            .filter(|coin| coin.lock.epoch == current)
            .map(|coin| {
                Ok(Coin {
                    txid: zec::parse_id(&coin.txid)?,
                    index: coin.index,
                    value: coin.value,
                    commitment: committees[current].0.commitment(coin.lock.tag.as_ref()),
                })
            })
            .collect::<Res<_>>()?;
        if coins.is_empty() {
            return Err("the bridge holds no coins yet; make a deposit first".to_owned());
        }
        let total: u64 = coins.iter().map(|coin| coin.value).sum();
        let thief = Payment {
            value: total / 2,
            commitment: [0x66; 32],
        };
        let expiry = self.world.chain.height() + 40;
        let txid = zec::show(Unsigned::new(&coins, &[thief], expiry, false)?.txid()?);
        progress.detail(json!({ "zcash_tx": txid, "value": total }));
        progress.step("It asks all 16 signers to sign");
        let members = self.state().committees[current].clone();
        let body = json!({ "session": self.id, "txid": txid, "shared": false });
        let replies = self.ask(&members, "/sign", &body);
        let signed = replies.iter().filter(|(_, reply)| reply.is_ok()).count();
        let refusals: Vec<Value> = replies
            .iter()
            .filter_map(|(operator, reply)| {
                let error = reply.as_ref().err()?;
                Some(json!({ "operator": operator, "error": error }))
            })
            .collect();
        progress.detail(json!({ "refusals": refusals }));
        if signed > 0 {
            return Err(format!("{signed} signers signed a payment nobody approved"));
        }
        Ok(())
    }

    /// Replaces the operators `out` with those on standby and moves the coins to the new
    /// committee's vault. The old committee signs that move.
    fn rotate(&self, progress: &Progress, out: &[usize]) -> Res<()> {
        let (mut members, rotations) = {
            let state = self.state();
            let members = state.committees.last().cloned().unwrap_or_default();
            (members, state.committees.len())
        };
        if rotations > MAX_ROTATIONS {
            return Err("this session has rotated often enough; start a new one".to_owned());
        }
        let standby: Vec<usize> = (0..OPERATORS).filter(|o| !members.contains(o)).collect();
        let leaving: Vec<usize> = members
            .iter()
            .copied()
            .filter(|m| out.contains(m))
            .collect();
        if leaving.is_empty() || leaving.len() > standby.len() || leaving.len() != out.len() {
            return Err(format!("choose 1 to {} current signers", standby.len()));
        }
        let joining = &standby[..leaving.len()];
        let coins = self.coins()?;
        let old_coins = coins.len();
        if old_coins > 0 {
            // Checked first, so that a rotation does not stop halfway.
            self.afford(self.fee(&coins, 1, can_share(&coins))?)?;
        }
        progress.set("leaving", json!(leaving));
        progress.set("joining", json!(joining));
        progress.step("The new signers bring their own keys");
        let (new_keys, _) = self.new_keys(joining, true)?;
        let mut keys = self.member_keys(&members, &leaving)?;
        keys.extend(new_keys);
        members.retain(|m| !leaving.contains(m));
        members.extend(joining);
        members.sort_unstable();
        progress.step("The bridge contract records the new committee and its new vault");
        let outcome = self.install(&keys, members)?;
        progress.near(&outcome);
        self.refresh()?;
        if old_coins > 0 {
            self.gather(progress)?;
        }
        Ok(())
    }

    /// The current committee's keys, without those of `leaving`.
    fn member_keys(&self, members: &[usize], leaving: &[usize]) -> Res<Vec<String>> {
        let committees = self.committees()?;
        let (_, keys) = committees.last().ok_or("there is no committee yet")?;
        let state = self.state();
        let stays = |key: &String| {
            let owner = state.owners.get(key);
            owner.is_some_and(|owner| members.contains(owner) && !leaving.contains(owner))
        };
        Ok(keys.iter().map(hex::encode).filter(stays).collect())
    }

    /// Spends the same number of equal vault coins twice: with separate signatures for
    /// every coin, as NU8 requires, and with one shared set, which NU9 allows.
    fn compare(&self, progress: &Progress, count: usize) -> Res<()> {
        progress.step("Taking a turn, since one comparison runs at a time");
        let _turn = self
            .world
            .heavy
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Enough for the coins, and for the fees of splitting and of merging them again.
        let coins = 2 * count as u64 * COMPARED_COIN;
        let fees = count as u64 * 600_000 + 5 * ZEC / 100;
        self.fund_fees(progress, coins + fees, fees)?;

        let mut equal = vec![];
        let mut source = self.largest_deposit(coins + fees)?;
        let mut left = 2 * count;
        while left > 0 {
            let batch = left.min(OUTPUTS_PER_TX);
            left -= batch;
            let mut values = vec![COMPARED_COIN; batch];
            let fee = self.fee(std::slice::from_ref(&source), batch + 1, false)?;
            let rest = source.value - fee - batch as u64 * COMPARED_COIN;
            values.push(rest);
            progress.step(&format!(
                "The bridge contract approves making {batch} equal vault coins"
            ));
            let txid = self.approve_move(progress, std::slice::from_ref(&source), &values)?;
            self.sign_and_settle(progress, "Split into equal coins", &txid, false, false)?;
            let lock = Lock {
                epoch: self.state().committees.len() - 1,
                tag: None,
            };
            let coin = |index: usize, value: u64| Held {
                txid: txid.clone(),
                index: index as u32,
                value,
                lock,
            };
            equal.extend((0..batch).map(|index| coin(index, COMPARED_COIN)));
            source = coin(batch, rest);
        }

        let (separate, together) = equal.split_at(count);
        let separate = self.merge(progress, separate, false)?;
        progress.set("separate", separate);
        let together = self.merge(progress, together, true)?;
        progress.set("together", together);
        Ok(())
    }

    fn largest_deposit(&self, at_least: u64) -> Res<Held> {
        let coins = self
            .coins()?
            .into_iter()
            .filter(|coin| coin.lock.tag.is_some());
        coins
            .max_by_key(|coin| coin.value)
            .filter(|coin| coin.value >= at_least)
            .ok_or("the deposit is missing".to_owned())
    }

    /// Merges equal coins into one, and returns what that took.
    fn merge(&self, progress: &Progress, coins: &[Held], shared: bool) -> Res<Value> {
        let per_tx = if shared { coins.len() } else { SEPARATE_PER_TX };
        let (mut bytes, mut fee, mut signatures, mut txs) = (0, 0, 0, 0);
        let mut signing = Duration::ZERO;
        for coins in coins.chunks(per_tx) {
            let cost = self.fee(coins, 1, shared)?;
            self.afford(cost)?;
            let how = if shared {
                "with one set of signatures"
            } else {
                "separately"
            };
            progress.step(&format!(
                "The bridge contract approves spending {} coins {how}",
                coins.len()
            ));
            let total: u64 = coins.iter().map(|coin| coin.value).sum();
            let txid = self.approve_move(progress, coins, &[total - cost])?;
            let title = if shared {
                "Merge, signed together"
            } else {
                "Merge, signed separately"
            };
            let settled = self.sign_and_settle(progress, title, &txid, shared, false)?;
            bytes += settled.bytes;
            fee += settled.fee;
            signatures += settled.signatures;
            signing += settled.signing;
            txs += 1;
        }
        Ok(json!({
            "coins": coins.len(), "transactions": txs, "signatures": signatures,
            "bytes": bytes, "fee": fee, "signing_ms": signing.as_millis() as u64,
        }))
    }
}

/// The signatures of one transaction while they come in.
struct Signatures<'a> {
    session: &'a Session,
    progress: &'a Progress<'a>,
    body: Value,
    members: Vec<usize>,
    have: Vec<Signed>,
}

/// What one operator signed.
struct Signed {
    operator: usize,
    public_key: Vec<u8>,
    /// One for each digest.
    signatures: Vec<Vec<u8>>,
}

impl<'a> Signatures<'a> {
    fn new(
        session: &'a Session,
        progress: &'a Progress<'a>,
        txid: &str,
        shared: bool,
        epoch: usize,
    ) -> Self {
        Self {
            session,
            progress,
            body: json!({ "session": session.id, "txid": txid, "shared": shared }),
            members: session.state().committees[epoch].clone(),
            have: vec![],
        }
    }

    /// Asks members until `needed` of them have signed. Those who are offline are asked
    /// again, so the transaction continues when they come back.
    fn collect(&mut self, needed: usize) -> Res<()> {
        let start = Instant::now();
        while self.have.len() < needed {
            let mut waiting: Vec<usize> = self
                .members
                .iter()
                .copied()
                .filter(|member| self.have.iter().all(|have| have.operator != *member))
                .collect();
            let mut missing = json!({});
            while self.have.len() < needed && !waiting.is_empty() {
                let batch =
                    waiting.split_off(waiting.len() - waiting.len().min(needed - self.have.len()));
                for (operator, reply) in self.session.ask(&batch, "/sign", &self.body) {
                    match reply {
                        Ok(reply) => self.have.push(read_signatures(operator, &reply)?),
                        Err(error) => missing[operator.to_string()] = error.into(),
                    }
                }
            }
            self.show(needed, missing);
            if self.have.len() < needed {
                if start.elapsed() > PATIENCE {
                    return Err("not enough signers came back in time".to_owned());
                }
                *self.session.seen.lock().map_err(text)? = Instant::now();
                thread::sleep(Duration::from_millis(500));
            }
        }
        Ok(())
    }

    fn show(&self, needed: usize, missing: Value) {
        let signed: Vec<usize> = self.have.iter().map(|have| have.operator).collect();
        self.progress.set(
            "signing",
            json!({
                "needed": REQUIRED, "signed": signed, "missing": missing,
                "members": self.members, "waiting": self.have.len() < needed,
            }),
        );
    }
}

fn read_signatures(operator: usize, reply: &Value) -> Res<Signed> {
    let bytes = |value: &Value| hex::decode(value.as_str().unwrap_or_default()).map_err(text);
    let signatures = reply["signatures"].as_array().ok_or("no signatures")?;
    let signatures = signatures.iter().map(bytes).collect::<Res<_>>()?;
    let public_key = bytes(&reply["public_key"])?;
    Ok(Signed {
        operator,
        public_key,
        signatures,
    })
}

/// Puts the signatures into the transaction.
fn assemble(
    approved: &Approved,
    committee: &Committee,
    signed: &[Signed],
) -> Res<zcash_primitives::transaction::Transaction> {
    let digests = approved.unsigned.digests()?.len();
    let scripts = (0..digests).map(|digest| {
        let given: Vec<_> = signed
            .iter()
            .filter_map(|by| Some((by.public_key.clone(), by.signatures.get(digest)?.clone())))
            .collect();
        committee.input_script(approved.locks[digest].tag.as_ref(), &given)
    });
    approved.unsigned.finish(scripts.collect())
}

/// The ID of the transaction a contract call approved, from the event it logged.
fn approved_id(outcome: &Outcome) -> Res<String> {
    outcome
        .logs
        .iter()
        .filter_map(|log| serde_json::from_str::<Value>(log.strip_prefix("EVENT_JSON:")?).ok())
        .find(|event| event["event"] == "generate_btc_pending_info")
        .and_then(|event| Some(event["data"][0]["btc_pending_id"].as_str()?.to_owned()))
        .ok_or("the bridge contract did not approve a transaction".to_owned())
}

/// Coins can share signatures if they are at one address.
fn can_share(coins: &[Held]) -> bool {
    coins.len() > 1 && coins.iter().all(|coin| coin.lock == coins[0].lock)
}

/// The fewest coins of one committee that hold `value`, the newest committee's first. The
/// change is then smaller than each of them, as the contract requires.
fn pick(coins: &[Held], value: u64) -> Res<Vec<Held>> {
    let newest = coins.iter().map(|coin| coin.lock.epoch).max();
    for epoch in (0..=newest.ok_or("the bridge holds no coins yet")?).rev() {
        let mut own: Vec<&Held> = coins.iter().filter(|c| c.lock.epoch == epoch).collect();
        own.sort_by_key(|coin| std::cmp::Reverse(coin.value));
        let mut picked = vec![];
        let mut total = 0;
        for coin in own {
            picked.push(coin.clone());
            total += coin.value;
            if total >= value {
                return Ok(picked);
            }
        }
    }
    Err("the bridge does not hold that much at one committee".to_owned())
}

/// An amount as people write it.
fn zec(value: u64) -> String {
    let text = format!("{}.{:08}", value / ZEC, value % ZEC);
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn base64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(value: u64, epoch: usize, tag: Option<[u8; 32]>) -> Held {
        let lock = Lock { epoch, tag };
        Held {
            txid: "00".repeat(32),
            index: 0,
            value,
            lock,
        }
    }

    #[test]
    fn picks_the_fewest_coins_with_change_below_the_smallest() {
        let coins = [3, 9, 5, 1].map(|value| held(value, 0, None));
        let values = |target| -> Vec<u64> {
            pick(&coins, target)
                .unwrap()
                .iter()
                .map(|coin| coin.value)
                .collect()
        };
        assert_eq!(values(4), [9]);
        assert_eq!(values(10), [9, 5]);
        assert_eq!(values(18), [9, 5, 3, 1]);
        for target in 1..=18 {
            let picked = values(target);
            let change = picked.iter().sum::<u64>() - target;
            assert!(change < *picked.last().unwrap());
        }
        assert!(pick(&coins, 19).is_err());
    }

    #[test]
    fn one_transaction_never_mixes_committees() {
        let coins = [held(9, 0, None), held(4, 1, None), held(2, 1, None)];
        let epochs = |target| -> Vec<usize> {
            pick(&coins, target)
                .unwrap()
                .iter()
                .map(|coin| coin.lock.epoch)
                .collect()
        };
        assert_eq!(epochs(5), [1, 1]);
        assert_eq!(epochs(7), [0]);
        assert!(pick(&coins, 10).is_err());
    }

    #[test]
    fn only_coins_at_one_address_share() {
        let tag = Some([7; 32]);
        assert!(can_share(&[held(1, 0, None), held(2, 0, None)]));
        assert!(can_share(&[held(1, 0, tag), held(2, 0, tag)]));
        assert!(!can_share(&[held(1, 0, None), held(2, 0, tag)]));
        assert!(!can_share(&[held(1, 0, None), held(2, 1, None)]));
        assert!(!can_share(&[held(1, 0, None)]));
    }

    #[test]
    fn writes_amounts_as_people_do() {
        assert_eq!(zec(545_000), "0.00545");
        assert_eq!(zec(2 * ZEC), "2");
    }
}
