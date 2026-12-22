//! Post-quantum custody: the bridge's coins are held by k-of-n Bonsai multisig addresses.
//!
//! The contract keeps a numbered list of committees. The newest one receives deposits and
//! change; coins of the earlier ones stay spendable and are moved with
//! `active_utxo_management`. A coin's `path` names the script it is locked to:
//!
//! - `pq/<epoch>/` is the committee's vault, the plain threshold script;
//! - `pq/<epoch>/<tag>` is a deposit address: `<tag> OP_DROP` before the same script. The
//!   tag is the hash of the deposit message, as in the ECDSA derivation path. It makes each
//!   address unique and does not change who can spend from it.
//!
//! Signatures never reach this contract. A v7 transaction ID does not cover them, so the
//! contract records the exact transaction it approves, the committee signs that one off
//! chain, and the light client proves that this ID was mined.
use crate::near_expect::NearExpect;
use crate::*;
use near_plugins::access_control_any;
use zcash_address::unified::{self, Encoding, PqP2shReceiver, PqScheme, Receiver, Revision, Uitem};
use zcash_address::{ToAddress, ZcashAddress};
use zcash_script::pq::{OP_CHECKPQSIG, OP_CHECKPQSIGADD};
use zcash_transparent::bundle::pq::{Commitment, BONSAI_PUBLIC_KEY_BYTES};

const EPOCHS_KEY: &[u8] = b"pq_epochs";
const COMMITTEE_KEY: &[u8] = b"pq_committee";
const PATH_PREFIX: &str = "pq/";

const MIN_KEYS: usize = 2;
const MAX_KEYS: usize = 16;
const OP_1: u8 = 0x51;
const OP_DROP: u8 = 0x75;
const OP_NUMEQUAL: u8 = 0x9c;
/// The push of a Bonsai signature: the opcode, a two-byte length and the signature.
const SIGNATURE_PUSH_BYTES: usize = 3 + zcash_script::pq::MAX_ARGUMENT_BYTES;

/// `required` of these Bonsai keys must sign.
#[near(serializers = [borsh])]
#[cfg_attr(not(target_arch = "wasm32"), derive(Debug))]
pub struct Committee {
    required: u8,
    keys: Vec<[u8; BONSAI_PUBLIC_KEY_BYTES]>,
}

#[near(serializers = [json])]
#[cfg_attr(not(target_arch = "wasm32"), derive(Debug))]
pub struct CommitteeView {
    pub epoch: u32,
    pub required: u8,
    pub public_keys: Vec<String>,
    pub vault_address: String,
}

impl Committee {
    /// The keys must be in ascending order, so that one set of keys has one script.
    pub fn new(required: u8, keys: Vec<[u8; BONSAI_PUBLIC_KEY_BYTES]>) -> Self {
        require!(
            (MIN_KEYS..=MAX_KEYS).contains(&keys.len()),
            "ERR_COMMITTEE: a committee has 2 to 16 keys"
        );
        require!(
            keys.windows(2).all(|pair| pair[0] < pair[1]),
            "ERR_COMMITTEE: keys must be different and in ascending order"
        );
        require!(
            required > 0 && usize::from(required) <= keys.len(),
            "ERR_COMMITTEE: invalid number of required signatures"
        );
        Self { required, keys }
    }

    /// The script an address commits to. It is the threshold template of ZIP 273, after the
    /// tag if the address has one.
    pub fn body(&self, tag: Option<&[u8; 32]>) -> Vec<u8> {
        let mut body = Vec::with_capacity(36 + self.keys.len() * (BONSAI_PUBLIC_KEY_BYTES + 2));
        if let Some(tag) = tag {
            body.push(32);
            body.extend_from_slice(tag);
            body.push(OP_DROP);
        }
        for (index, key) in self.keys.iter().enumerate() {
            body.push(BONSAI_PUBLIC_KEY_BYTES as u8);
            body.extend_from_slice(key);
            body.push(if index == 0 {
                OP_CHECKPQSIG
            } else {
                OP_CHECKPQSIGADD
            });
        }
        body.push(OP_1 + self.required - 1);
        body.push(OP_NUMEQUAL);
        body
    }

    fn receiver(&self, tag: Option<&[u8; 32]>) -> PqP2shReceiver {
        let commitment = Commitment::from_body(&self.body(tag));
        PqP2shReceiver::from_parts(PqScheme::BONSAI, *commitment.as_bytes())
    }

    pub fn output_script(&self, tag: Option<&[u8; 32]>) -> ScriptBuf {
        let mut script = network::PQ_OUTPUT_SCRIPT_PREFIX.to_vec();
        script.extend_from_slice(&self.receiver(tag).to_bytes());
        ScriptBuf::from_bytes(script)
    }

    fn address(&self, tag: Option<&[u8; 32]>, chain: &network::Chain) -> String {
        let network = match chain {
            network::Chain::ZcashMainnet => zcash_protocol::consensus::NetworkType::Main,
            _ => zcash_protocol::consensus::NetworkType::Test,
        };
        let receiver = Uitem::Data(Receiver::PqP2sh(self.receiver(tag)));
        let address = unified::Address::try_from_items(Revision::R2, vec![receiver])
            .unwrap_or_else(|_| env::panic_str("ERR_PQ_ADDRESS"));
        ZcashAddress::from_unified(network, address).encode()
    }

    /// The length of an input script with the required number of signatures: one push for
    /// each key, empty for those that do not sign, and a push of the script itself.
    pub fn input_script_len(&self, tag: Option<&[u8; 32]>) -> usize {
        let required = usize::from(self.required);
        let body = self.body(tag).len();
        let body_push = match body {
            0..=75 => 1,
            76..=255 => 2,
            _ => 3,
        };
        required * SIGNATURE_PUSH_BYTES + (self.keys.len() - required) + body_push + body
    }
}

fn epochs() -> u32 {
    env::storage_read(EPOCHS_KEY).map_or(0, |bytes| {
        u32::try_from_slice(&bytes).near_expect("ERR_COMMITTEE_STATE")
    })
}

fn committee_key(epoch: u32) -> Vec<u8> {
    [COMMITTEE_KEY, &epoch.to_le_bytes()].concat()
}

fn committee(epoch: u32) -> Committee {
    let bytes = env::storage_read(&committee_key(epoch))
        .unwrap_or_else(|| env::panic_str("ERR_COMMITTEE: unknown epoch"));
    Committee::try_from_slice(&bytes).near_expect("ERR_COMMITTEE_STATE")
}

/// Whether a Bonsai committee holds the bridge's coins.
pub(crate) fn is_active() -> bool {
    epochs() > 0
}

/// All epochs, newest first.
fn newest_first() -> impl Iterator<Item = u32> {
    (0..epochs()).rev()
}

fn vault_path(epoch: u32) -> String {
    format!("{PATH_PREFIX}{epoch}/")
}

/// The committee and tag that `path` names, or `None` for an ECDSA derivation path.
fn parse_path(path: &str) -> Option<(Committee, Option<[u8; 32]>)> {
    let (epoch, tag) = path.strip_prefix(PATH_PREFIX)?.split_once('/')?;
    let epoch = epoch.parse().ok()?;
    let tag = match tag {
        "" => None,
        tag => Some(parse_tag(tag)),
    };
    Some((committee(epoch), tag))
}

fn parse_tag(tag: &str) -> [u8; 32] {
    hex::decode(tag)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .near_expect("ERR_COMMITTEE: invalid deposit tag")
}

/// The output script of a coin with this path if a Bonsai committee holds it.
pub(crate) fn output_script(path: &str) -> Option<ScriptBuf> {
    parse_path(path).map(|(committee, tag)| committee.output_script(tag.as_ref()))
}

/// The length of the input script that spends a committee's coin.
pub(crate) fn input_script_len(path: &str) -> Option<usize> {
    parse_path(path).map(|(committee, tag)| committee.input_script_len(tag.as_ref()))
}

/// The path of a new deposit with this tag that pays `script`. A payment to an earlier
/// committee's address still counts: that committee can still move the coin.
pub(crate) fn deposit_path(tag: &str, script: &ScriptBuf) -> Option<String> {
    let bytes = parse_tag(tag);
    newest_first()
        .find(|epoch| committee(*epoch).output_script(Some(&bytes)) == *script)
        .map(|epoch| format!("{}{tag}", vault_path(epoch)))
}

/// The path of an output that pays one of the committees' vaults. A transaction that was
/// approved before a rotation pays its change to the committee of that time.
pub(crate) fn change_path(script: &ScriptBuf) -> Option<String> {
    newest_first()
        .find(|epoch| committee(*epoch).output_script(None) == *script)
        .map(vault_path)
}

/// Where to send a deposit with this tag, or `None` while there is no committee.
pub(crate) fn deposit_address(tag: &str, chain: &network::Chain) -> Option<String> {
    let epoch = newest_first().next()?;
    Some(committee(epoch).address(Some(&parse_tag(tag)), chain))
}

#[near]
impl Contract {
    /// Hands custody to a new committee: from now on deposits and change go to its
    /// addresses. The coins of the earlier committee stay where they are until
    /// `active_utxo_management` moves them.
    ///
    /// Keys are 40-byte Bonsai public keys in hex. Returns the new committee's epoch.
    #[access_control_any(roles(Role::DAO))]
    pub fn rotate_committee(&mut self, required: u8, public_keys: Vec<String>) -> u32 {
        let keys = public_keys
            .iter()
            .map(|key| {
                hex::decode(key)
                    .ok()
                    .and_then(|bytes| bytes.try_into().ok())
                    .near_expect("ERR_COMMITTEE: invalid public key")
            })
            .collect();
        let new = Committee::new(required, keys);
        let vault = new.address(None, &self.internal_config().chain);
        let epoch = epochs();
        env::storage_write(
            &committee_key(epoch),
            &near_sdk::borsh::to_vec(&new).near_expect("ERR_COMMITTEE_STATE"),
        );
        env::storage_write(EPOCHS_KEY, &(epoch + 1).to_le_bytes());
        self.internal_mut_config().change_address = Some(vault);
        epoch
    }

    /// Every committee so far, oldest first. The last one is current.
    pub fn get_committees(&self) -> Vec<CommitteeView> {
        (0..epochs())
            .map(|epoch| {
                let committee = committee(epoch);
                CommitteeView {
                    epoch,
                    required: committee.required,
                    vault_address: committee.address(None, &self.internal_config().chain),
                    public_keys: committee.keys.iter().map(hex::encode).collect(),
                }
            })
            .collect()
    }
}

#[cfg(all(test, feature = "demo-chain"))]
mod tests {
    use super::*;
    use crate::psbt_wrapper::PsbtWrapper;
    use bitcoin::hashes::Hash;

    /// 100 coins of one 11-of-16 vault, spent with one shared set of 11 signatures in a
    /// transaction that a Zakura v1.10.3 node mined on a chain with NU9 active.
    /// `stack/examples/spike.rs` wrote it.
    fn mined() -> Value {
        serde_json::from_str(include_str!("../../tests/data/nu9_shared_vault_spend.json")).unwrap()
    }

    fn keys(count: usize) -> Vec<[u8; BONSAI_PUBLIC_KEY_BYTES]> {
        let mined = mined();
        let keys = mined["public_keys"].as_array().unwrap();
        keys.iter()
            .take(count)
            .map(|key| {
                hex::decode(key.as_str().unwrap())
                    .unwrap()
                    .try_into()
                    .unwrap()
            })
            .collect()
    }

    fn keys_hex(from: usize, count: usize) -> Vec<String> {
        keys(from + count)[from..].iter().map(hex::encode).collect()
    }

    #[test]
    fn rebuilds_a_mined_vault_spend_from_public_data() {
        let mined = mined();
        let env = init_unit_env();
        let committee = Committee::new(11, keys(16));
        let vault = committee.output_script(None);
        let tag = parse_tag(mined["tag"].as_str().unwrap());
        assert_eq!(
            hex::encode(&vault.as_bytes()[3..]),
            mined["vault_commitment"].as_str().unwrap()
        );
        assert_eq!(
            hex::encode(&committee.output_script(Some(&tag)).as_bytes()[3..]),
            mined["deposit_commitment"].as_str().unwrap()
        );

        let count = mined["count"].as_u64().unwrap();
        let first = mined["first_index"].as_u64().unwrap();
        let value = mined["coin_value"].as_u64().unwrap();
        let fee = mined["fee"].as_u64().unwrap();
        let txid: bitcoin::Txid = mined["coin_txid"].as_str().unwrap().parse().unwrap();
        assert_ne!(txid.as_byte_array(), &[0; 32]);
        let to_vault = |value| TxOut {
            value: Amount::from_sat(value),
            script_pubkey: vault.clone(),
        };
        let new_psbt = |coins: u64| {
            let mut psbt = PsbtWrapper::new(
                (first..first + coins)
                    .map(|vout| OutPoint::new(txid, vout as u32))
                    .collect(),
                vec![to_vault(coins * value - fee)],
                None,
                mined["expiry"].as_u64().unwrap() as u32,
                200,
                None,
                env.contract.internal_config(),
            );
            psbt.set_input_utxo((0..coins).map(|_| to_vault(value)).collect());
            psbt.set_pq_input_script_len(Some(committee.input_script_len(None)));
            psbt
        };
        let psbt = new_psbt(count);
        assert_eq!(psbt.get_min_fee().into_u64(), fee);
        assert_eq!(
            new_psbt(1).get_min_fee().into_u64(),
            mined["deposit_fee"].as_u64().unwrap()
        );

        // What the contract keeps while the committee signs is enough to verify it later.
        let unsigned = psbt.committee_tx_bytes().unwrap();
        let unsigned =
            WrappedTransaction::decode(&unsigned, &network::Chain::ZcashTestnet).unwrap();
        assert_eq!(unsigned.output(), vec![to_vault(count * value - fee)]);
        assert_eq!(
            unsigned.compute_txid().to_string(),
            mined["txid"].as_str().unwrap()
        );
        let restored = PsbtWrapper::deserialize(&psbt.serialize());
        assert!(restored.spends_committee_coins());
        assert_eq!(restored.get_pending_id(), mined["txid"].as_str().unwrap());
    }

    #[test]
    fn rotation_moves_new_addresses_and_keeps_old_ones_valid() {
        let mut env = init_unit_env();
        let contract = &mut env.contract;
        let tag = "11".repeat(32);
        let chain = network::Chain::ZcashTestnet;
        assert!(deposit_address(&tag, &chain).is_none());

        assert_eq!(contract.rotate_committee(11, keys_hex(0, 16)), 0);
        let old_address = deposit_address(&tag, &chain).unwrap();
        let old_vault = contract.internal_config().get_change_script_pubkey();
        assert_eq!(contract.rotate_committee(2, keys_hex(5, 3)), 1);
        let new_address = deposit_address(&tag, &chain).unwrap();
        let new_vault = contract.internal_config().get_change_script_pubkey();
        assert_ne!(old_address, new_address);
        assert_ne!(old_vault, new_vault);

        let script = |address: &str| {
            contract
                .internal_config()
                .target_script_pubkey(address)
                .unwrap()
        };
        for (address, vault, epoch) in
            [(&old_address, &old_vault, 0), (&new_address, &new_vault, 1)]
        {
            let path = format!("pq/{epoch}/{tag}");
            assert_eq!(
                contract.deposit_utxo_path(tag.clone(), &script(address)),
                path
            );
            assert_eq!(contract.utxo_script_pubkey(&path), script(address));
            let path = format!("pq/{epoch}/");
            assert_eq!(contract.change_utxo_path(vault), Some(path.clone()));
            assert_eq!(contract.utxo_script_pubkey(&path), *vault);
        }
        // Another depositor's address and a stranger's address are nobody's change.
        assert_eq!(contract.change_utxo_path(&script(&new_address)), None);
        let committees = contract.get_committees();
        assert_eq!(committees.len(), 2);
        assert_eq!(script(&committees[0].vault_address), old_vault);
        assert_eq!(committees[1].public_keys.len(), 3);
    }

    #[test]
    #[should_panic(expected = "Invalid deposit tx_bytes")]
    fn a_deposit_for_someone_else_is_refused() {
        let mut env = init_unit_env();
        env.contract.rotate_committee(11, keys_hex(0, 16));
        let theirs = Committee::new(11, keys(16)).output_script(Some(&[0x22; 32]));
        env.contract.deposit_utxo_path("11".repeat(32), &theirs);
    }

    #[test]
    #[should_panic(expected = "keys must be different and in ascending order")]
    fn a_repeated_key_is_refused() {
        let key = keys(1)[0];
        Committee::new(2, vec![key, key]);
    }

    #[test]
    #[should_panic(expected = "invalid number of required signatures")]
    fn more_signatures_than_keys_are_refused() {
        Committee::new(3, keys(2));
    }
}
