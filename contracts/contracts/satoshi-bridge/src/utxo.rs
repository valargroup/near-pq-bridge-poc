use crate::near_expect::NearExpect;
#[cfg(feature = "zcash")]
use crate::zcash_utils::committee;
use crate::ScriptBuf;
use crate::{
    generate_utxo_storage_key, near, psbt_wrapper::PsbtWrapper, u64_dec_format, CompactTxProof,
    Contract, Deserialize, OutPoint, Serialize, TxOut,
};
use near_sdk::json_types::Base64VecU8;
use near_sdk::{env, require};

#[near(serializers = [borsh, json])]
#[derive(Clone)]
#[cfg_attr(not(target_arch = "wasm32"), derive(Debug))]
pub struct UTXO {
    pub path: String,
    pub tx_bytes: Vec<u8>,
    pub vout: usize,
    #[serde(with = "u64_dec_format")]
    pub balance: u64,
}

#[near(serializers = [borsh, json])]
#[derive(Clone)]
#[cfg_attr(not(target_arch = "wasm32"), derive(Debug))]
pub enum VUTXO {
    Current(UTXO),
}

impl VUTXO {
    pub fn get_path(&self) -> String {
        match self {
            VUTXO::Current(c) => c.path.clone(),
        }
    }

    pub fn get_amount(&self) -> u64 {
        match self {
            VUTXO::Current(c) => c.balance,
        }
    }
}

impl From<VUTXO> for UTXO {
    fn from(v: VUTXO) -> Self {
        match v {
            VUTXO::Current(c) => c,
        }
    }
}

impl From<&VUTXO> for UTXO {
    fn from(v: &VUTXO) -> Self {
        match v {
            VUTXO::Current(c) => c.clone(),
        }
    }
}

impl From<UTXO> for VUTXO {
    fn from(c: UTXO) -> Self {
        VUTXO::Current(c)
    }
}

impl Contract {
    pub fn remove_vutxo_by_psbt(&mut self, psbt: &PsbtWrapper) -> (Vec<String>, Vec<VUTXO>) {
        let mut utxo_storage_keys = vec![];
        let vutxos = psbt
            .get_utxo_storage_keys()
            .into_iter()
            .map(|utxo_storage_key| {
                utxo_storage_keys.push(utxo_storage_key.clone());
                self.data_mut()
                    .utxos
                    .remove(&utxo_storage_key)
                    .unwrap_or_else(|| {
                        env::panic_str(&format!("UTXO {} not exist", utxo_storage_key))
                    })
            })
            .collect::<Vec<_>>();
        (utxo_storage_keys, vutxos)
    }
}

impl Contract {
    /// The output script of a coin with this path.
    pub(crate) fn utxo_script_pubkey(&self, path: &str) -> ScriptBuf {
        #[cfg(feature = "zcash")]
        if let Some(script) = committee::output_script(path) {
            return script;
        }
        self.generate_utxo_chain_address(path)
            .script_pubkey()
            .near_expect("Invalid address")
    }

    /// The path of the deposit coin that pays `script`, for the deposit message whose hash
    /// is `tag`.
    pub(crate) fn deposit_utxo_path(&self, tag: String, script: &ScriptBuf) -> String {
        #[cfg(feature = "zcash")]
        if let Some(path) = committee::deposit_path(&tag, script) {
            return path;
        }
        require!(
            self.internal_config()
                .chain_signatures_root_public_key
                .is_some()
                && self.utxo_script_pubkey(&tag) == *script,
            "Invalid deposit tx_bytes"
        );
        tag
    }

    /// The path of an output that returns change to the bridge, or `None` if `script`
    /// belongs to someone else.
    pub(crate) fn change_utxo_path(&self, script: &ScriptBuf) -> Option<String> {
        let ecdsa_path = env::current_account_id().to_string();
        #[cfg(feature = "zcash")]
        if committee::is_active() {
            // A transaction approved before the first committee took over pays its change
            // to the ECDSA address.
            return committee::change_path(script).or_else(|| {
                (self
                    .internal_config()
                    .chain_signatures_root_public_key
                    .is_some()
                    && self.utxo_script_pubkey(&ecdsa_path) == *script)
                    .then_some(ecdsa_path)
            });
        }
        (self.internal_config().get_change_script_pubkey() == *script).then_some(ecdsa_path)
    }

    pub fn internal_set_utxo(&mut self, utxo_storage_key: &str, utxo: UTXO) {
        self.data_mut()
            .utxos
            .insert(utxo_storage_key.to_owned(), utxo.into());
    }

    pub fn internal_set_utxo_in_progress(&mut self, utxo_storage_key: &str, status: UTXOStatus) {
        self.data_mut()
            .utxos_in_progress
            .insert(utxo_storage_key.to_owned(), status);
    }

    pub fn internal_remove_utxo_in_progress(&mut self, utxo_storage_key: &str) {
        self.data_mut().utxos_in_progress.remove(utxo_storage_key);
    }
}

#[near(serializers = [json])]
pub struct PendingUTXOInfo {
    pub tx_id: String,
    pub utxo_storage_key: String,
    pub utxo: UTXO,
}

#[derive(Serialize, Deserialize)]
#[serde(crate = "near_sdk::serde", untagged)]
pub enum DepositTxProof {
    Full(Base64VecU8),
    Compact(CompactTxProof),
}

/// The only two facts the deposit path needs about the funding transaction,
/// produced from either [`DepositTxProof`] variant.
pub struct DepositTxSummary {
    pub tx_id: bitcoin::Txid,
    pub outputs: Vec<TxOut>,
}

pub fn out_point_to_utxo_storage_key(out_point: &OutPoint) -> String {
    generate_utxo_storage_key(out_point.txid.to_string(), out_point.vout)
}

#[near(serializers = [borsh, json])]
#[derive(Clone)]
#[cfg_attr(not(target_arch = "wasm32"), derive(Debug))]
pub enum UTXOStatus {
    DepositInProgress(VUTXO),
}
