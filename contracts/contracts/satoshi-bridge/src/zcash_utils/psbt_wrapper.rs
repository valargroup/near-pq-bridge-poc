use crate::near_expect::NearExpect;
use crate::network::ORCHARD_RAW_ADDRESS_SIZE;
use crate::zcash_utils::orchard_policy::{self, OrchardOutput, ParsedOrchardBundle};
use crate::zcash_utils::transaction::{
    pq_output, split_inputs, split_outputs, Transaction, ZcashTxOut,
};
use crate::*;
use bitcoin::hashes::Hash;
use bitcoin::{OutPoint, TxOut};
use near_sdk::{env, require};
use std::io;
use std::io::{Cursor, Read, Write};
use zcash_primitives::transaction::components::transparent::{
    read_txin, read_txout, write_txin, write_txout,
};
use zcash_primitives::transaction::fees::transparent::{InputSize, OutputView};
use zcash_primitives::transaction::fees::FeeRule;
use zcash_primitives::transaction::sighash::{
    PrecomputedSighashData, V7SighashData, V7SignatureContext,
};
use zcash_primitives::transaction::{TransactionData, TxVersion};
use zcash_protocol::consensus::{BlockHeight, BranchId};
use zcash_protocol::value::Zatoshis;
use zcash_script::script::Code;
use zcash_transparent::address::Script;
use zcash_transparent::bundle::Authorized;
use zcash_transparent::bundle::TxIn as ZcashTxIn;
use zcash_transparent::sighash::SighashType;

pub struct PsbtWrapper {
    branch_id: BranchId,
    expiry_height: u32,
    vin: Vec<ZcashTxIn<Authorized>>,
    vout: Vec<ZcashTxOut>,
    inputs_utxo: Vec<ZcashTxOut>,
    orchard: Option<ParsedOrchardBundle>,
    recipient_address: Option<String>,
    /// The size of the input script that will spend each committee coin, for the fee check.
    /// Not serialized: only a new transaction is checked.
    pq_input_script_len: Option<usize>,
}

impl PsbtWrapper {
    pub fn new(
        input: Vec<OutPoint>,
        output: Vec<TxOut>,
        orchard_bundle_bytes: Option<Vec<u8>>,
        expiry_height: u32,
        current_height: u32,
        recipient_address: Option<String>,
        config: &Config,
    ) -> Self {
        require!(!input.is_empty(), "empty input");
        // Allow empty output if we have an orchard bundle (funds go to shielded pool)
        require!(
            !output.is_empty() || orchard_bundle_bytes.is_some(),
            "empty output"
        );

        let sequence = bitcoin::Sequence::MAX;
        let vout = output
            .clone()
            .into_iter()
            .map(|o| {
                ZcashTxOut::new(
                    Zatoshis::from_u64(o.value.to_sat()).near_expect("ERR_INVALID_AMOUNT"),
                    Script(Code(o.script_pubkey.to_bytes())),
                )
            })
            .collect();

        let vin: Vec<ZcashTxIn<Authorized>> = input
            .into_iter()
            .map(|i| {
                ZcashTxIn::from_parts(
                    zcash_transparent::bundle::OutPoint::new(*i.txid.as_byte_array(), i.vout),
                    Script::default(),
                    sequence.0,
                )
            })
            .collect();

        let inputs = vec![
            ZcashTxOut::new(
                Zatoshis::from_u64(0).near_expect("ERR_INVALID_AMOUNT"),
                Script::default()
            );
            vin.len()
        ];

        let branch_id = get_branch_id(current_height, config);
        let orchard = orchard_policy::extract_orchard_bundle(orchard_bundle_bytes, branch_id)
            .unwrap_or_else(|_| {
                env::panic_str("ERR_INVALID_ORCHARD_BUNDLE: failed to extract Orchard bundle")
            });

        Self {
            branch_id,
            expiry_height,
            vout,
            vin,
            inputs_utxo: inputs,
            orchard,
            recipient_address,
            pq_input_script_len: None,
        }
    }

    pub fn validate_orchard_bundle(&self, expected_addr: String, chain: network::Chain) {
        orchard_policy::validate_orchard_bundle(
            self.orchard
                .as_ref()
                .near_expect("ERR_NO_ORCHARD_BUNDLE: Orchard bundle is required for validation"),
            &expected_addr,
            &chain,
        )
        .unwrap_or_else(|_| {
            env::panic_str("ERR_ORCHARD_VALIDATION: Orchard bundle validation failed")
        });
    }

    pub fn from_original_psbt(
        original_psbt: PsbtWrapper,
        output: Vec<TxOut>,
        orchard_bundle_bytes: Option<Vec<u8>>,
        expiry_height: u32,
        current_height: u32,
        config: &Config,
    ) -> Self {
        require!(
            !original_psbt.spends_committee_coins(),
            "ERR_COMMITTEE_RBF: a transaction signed by a committee cannot be replaced"
        );
        let vout = if output.is_empty() {
            original_psbt.vout.clone()
        } else {
            output
                .clone()
                .into_iter()
                .map(|o| {
                    ZcashTxOut::new(
                        Zatoshis::from_u64(o.value.to_sat()).near_expect("ERR_INVALID_AMOUNT"),
                        Script(Code(o.script_pubkey.to_bytes())),
                    )
                })
                .collect()
        };

        let branch_id = get_branch_id(current_height, config);
        let orchard = orchard_policy::extract_orchard_bundle(orchard_bundle_bytes, branch_id)
            .unwrap_or_else(|_| {
                env::panic_str("ERR_INVALID_ORCHARD_BUNDLE: failed to extract Orchard bundle")
            });

        Self {
            branch_id,
            expiry_height,
            vin: original_psbt.vin,
            vout,
            inputs_utxo: original_psbt.inputs_utxo,
            orchard,
            recipient_address: original_psbt.recipient_address,
            pq_input_script_len: None,
        }
    }

    pub fn set_input_utxo(&mut self, input_utxo: Vec<TxOut>) {
        input_utxo.iter().enumerate().for_each(|(i, v)| {
            self.inputs_utxo[i] = ZcashTxOut::new(
                Zatoshis::from_u64(v.value.to_sat()).near_expect("ERR_INVALID_AMOUNT"),
                Script(Code(v.script_pubkey.to_bytes())),
            )
        });
    }

    /// Whether a Bonsai committee holds the coins this transaction spends.
    pub fn spends_committee_coins(&self) -> bool {
        self.inputs_utxo
            .iter()
            .any(|coin| pq_output(coin).is_some())
    }

    /// The transaction without its signatures if a Bonsai committee signs it off chain.
    pub fn committee_tx_bytes(&self) -> Option<Vec<u8>> {
        self.spends_committee_coins()
            .then(|| self.build_zcash_tx().encode())
            .transpose()
            .unwrap_or_else(|_| env::panic_str("ERR_TX_ENCODE: failed to encode Zcash transaction"))
    }

    pub fn set_pq_input_script_len(&mut self, len: Option<usize>) {
        self.pq_input_script_len = len;
    }

    pub fn get_input_num(&self) -> usize {
        self.vin.len()
    }

    pub fn get_output_num(&self) -> usize {
        self.vout.len()
    }

    pub fn get_expiry_height(&self) -> Option<u32> {
        Some(self.expiry_height)
    }

    pub fn has_orchard_bundle(&self) -> bool {
        self.orchard.is_some()
    }

    pub fn get_orchard_output(&self) -> Option<&OrchardOutput> {
        self.orchard.as_ref().map(|orchard| &orchard.output)
    }

    /// Get the Orchard output amount by recovering it with the bridge OVK.
    /// Returns the amount in zatoshis (satoshis for ZCash).
    /// Panics if there is no Orchard bundle.
    pub fn get_orchard_output_amount(&self) -> u128 {
        self.orchard
            .as_ref()
            .near_expect("No Orchard bundle present")
            .amount()
    }

    pub fn get_utxo_storage_keys(&self) -> Vec<String> {
        self.vin
            .clone()
            .into_iter()
            .map(|out_point| {
                generate_utxo_storage_key(
                    zcash_protocol::TxId::from_bytes(*out_point.prevout().hash()).to_string(),
                    out_point.prevout().n(),
                )
            })
            .collect()
    }

    pub fn add_extra_outputs(&self, actual_received_amounts: &mut Vec<u128>) -> u128 {
        if let Some(orchard) = &self.orchard {
            actual_received_amounts.push(orchard.amount());
            return orchard.amount();
        }

        0
    }

    pub fn get_output(&self) -> Vec<TxOut> {
        self.vout
            .clone()
            .into_iter()
            .map(|i| TxOut {
                value: bitcoin::Amount::from_sat(i.value().into_u64()),
                script_pubkey: ScriptBuf::from_bytes(i.script_pubkey().0 .0.clone()),
            })
            .collect()
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::<u8>::new();
        let version: u8 = 4;
        buf.push(version);
        match self.branch_id {
            BranchId::Nu6 => buf.write_all(&[7u8; 1]).near_expect("ERR_PSBT_WRITE"),
            BranchId::Nu6_1 => buf.write_all(&[8u8; 1]).near_expect("ERR_PSBT_WRITE"),
            BranchId::Nu6_2 => buf.write_all(&[9u8; 1]).near_expect("ERR_PSBT_WRITE"),
            BranchId::Nu6_3 => buf.write_all(&[10u8; 1]).near_expect("ERR_PSBT_WRITE"),
            BranchId::Nu7 => buf.write_all(&[11u8; 1]).near_expect("ERR_PSBT_WRITE"),
            BranchId::Nu8 => buf.write_all(&[12u8; 1]).near_expect("ERR_PSBT_WRITE"),
            _ => unreachable!(),
        }
        buf.write_all(&self.expiry_height.to_le_bytes())
            .near_expect("ERR_PSBT_WRITE");

        let len = self.vin.len() as u64;
        buf.write_all(&len.to_le_bytes())
            .near_expect("ERR_PSBT_WRITE");

        for t in &self.vin {
            write_txin(&mut buf, t).near_expect("ERR_PSBT_WRITE");
        }

        let len = self.vout.len() as u64;
        buf.write_all(&len.to_le_bytes())
            .near_expect("ERR_PSBT_WRITE");

        for t in &self.vout {
            write_txout(&mut buf, t).near_expect("ERR_PSBT_WRITE");
        }

        let len = self.inputs_utxo.len() as u64;
        buf.write_all(&len.to_le_bytes())
            .near_expect("ERR_PSBT_WRITE");

        for t in &self.inputs_utxo {
            write_txout(&mut buf, t).near_expect("ERR_PSBT_WRITE");
        }

        if let Some(orchard) = &self.orchard {
            if is_ironwood(self.branch_id) {
                zcash_primitives::transaction::components::orchard::write_v6_bundle(
                    Some(&orchard.bundle),
                    &mut buf,
                )
                .near_expect("ERR_PSBT_WRITE");
            } else {
                zcash_primitives::transaction::components::orchard::write_v5_bundle(
                    Some(&orchard.bundle),
                    &mut buf,
                )
                .near_expect("ERR_PSBT_WRITE");
            }

            buf.write_all(&[1u8; 1]).near_expect("ERR_PSBT_WRITE");
            buf.write_all(&orchard.output.amount.to_le_bytes())
                .near_expect("ERR_PSBT_WRITE");
            buf.write_all(&orchard.output.recipient_addr)
                .near_expect("ERR_PSBT_WRITE");
        } else {
            buf.write_all(&[0u8; 1]).near_expect("ERR_PSBT_WRITE");
        }

        if let Some(recipient_address) = &self.recipient_address {
            buf.write_all(&[1u8; 1]).near_expect("ERR_PSBT_WRITE");
            let recipient_address_bytes = recipient_address.as_bytes();

            let len = recipient_address_bytes.len() as u64;
            buf.write_all(&len.to_le_bytes())
                .near_expect("ERR_PSBT_WRITE");

            buf.write_all(recipient_address_bytes)
                .near_expect("ERR_PSBT_WRITE");
        } else {
            buf.write_all(&[0u8; 1]).near_expect("ERR_PSBT_WRITE");
        }

        buf
    }
    pub fn serialize(&self) -> String {
        hex::encode(self.to_bytes())
    }

    pub fn deserialize(psbt_hex: &String) -> Self {
        let bytes = hex::decode(psbt_hex)
            .unwrap_or_else(|_| env::panic_str("ERR_INVALID_PSBT_HEX: failed to decode hex"));
        let mut rdr = Cursor::new(bytes);
        let version = read_u8(&mut rdr)
            .unwrap_or_else(|_| env::panic_str("ERR_INVALID_PSBT: failed to read version"));
        let branch_id = if version >= 2 {
            let branch_id_u8 = read_u8(&mut rdr)
                .unwrap_or_else(|_| env::panic_str("ERR_INVALID_PSBT: failed to read branch_id"));
            match branch_id_u8 {
                7 => BranchId::Nu6,
                8 => BranchId::Nu6_1,
                9 => BranchId::Nu6_2,
                10 => BranchId::Nu6_3,
                11 => BranchId::Nu7,
                12 => BranchId::Nu8,
                _ => env::panic_str("ERR_INVALID_PSBT: unsupported branch_id"),
            }
        } else {
            BranchId::Nu6_1
        };

        let expiry_height = read_u32_le(&mut rdr)
            .unwrap_or_else(|_| env::panic_str("ERR_INVALID_PSBT: failed to read expiry_height"));

        let vin_len = read_u64_le(&mut rdr)
            .unwrap_or_else(|_| env::panic_str("ERR_INVALID_PSBT: failed to read vin length"))
            as usize;
        let mut vin = Vec::with_capacity(vin_len);
        for _ in 0..vin_len {
            vin.push(
                read_txin(&mut rdr)
                    .unwrap_or_else(|_| env::panic_str("ERR_INVALID_PSBT: failed to read vin")),
            );
        }

        let vout_len = read_u64_le(&mut rdr)
            .unwrap_or_else(|_| env::panic_str("ERR_INVALID_PSBT: failed to read vout length"))
            as usize;
        let mut vout = Vec::with_capacity(vout_len);
        for _ in 0..vout_len {
            vout.push(
                read_txout(&mut rdr)
                    .unwrap_or_else(|_| env::panic_str("ERR_INVALID_PSBT: failed to read vout")),
            );
        }

        let inputs_len = read_u64_le(&mut rdr)
            .unwrap_or_else(|_| env::panic_str("ERR_INVALID_PSBT: failed to read inputs length"))
            as usize;
        let mut inputs = Vec::with_capacity(inputs_len);
        for _ in 0..inputs_len {
            inputs.push(
                read_txout(&mut rdr).unwrap_or_else(|_| {
                    env::panic_str("ERR_INVALID_PSBT: failed to read input utxo")
                }),
            );
        }

        let orchard_bundle = if version >= 3 {
            let result = if is_ironwood(branch_id) {
                zcash_primitives::transaction::components::orchard::read_v6_bundle(
                    &mut rdr,
                    branch_id,
                    orchard::ValuePool::Ironwood,
                )
            } else {
                zcash_primitives::transaction::components::orchard::read_v5_bundle(
                    &mut rdr, branch_id,
                )
            };
            result.unwrap_or_else(|_| {
                env::panic_str("ERR_INVALID_PSBT: failed to read Orchard bundle")
            })
        } else {
            None
        };

        let orchard = if let Some(orchard_bundle) = orchard_bundle {
            let is_some = read_u8(&mut rdr).unwrap_or_else(|_| {
                env::panic_str("ERR_INVALID_PSBT: failed to read orchard_output flag")
            });
            if is_some == 1 {
                let amount = read_u64_le(&mut rdr).unwrap_or_else(|_| {
                    env::panic_str("ERR_INVALID_PSBT: failed to read orchard amount")
                });
                let mut addr = [0u8; ORCHARD_RAW_ADDRESS_SIZE];
                for addr_byte in &mut addr {
                    *addr_byte = read_u8(&mut rdr).unwrap_or_else(|_| {
                        env::panic_str("ERR_INVALID_PSBT: failed to read orchard address")
                    });
                }

                Some(ParsedOrchardBundle {
                    bundle: orchard_bundle,
                    output: OrchardOutput {
                        amount,
                        recipient_addr: addr,
                    },
                })
            } else {
                None
            }
        } else {
            None
        };

        let recipient_address = if version >= 3 {
            let is_some = read_u8(&mut rdr).unwrap_or_else(|_| {
                env::panic_str("ERR_INVALID_PSBT: failed to read recipient_address flag")
            });
            if is_some == 1 {
                Some(read_string(&mut rdr).unwrap_or_else(|_| {
                    env::panic_str("ERR_INVALID_PSBT: failed to read recipient_address")
                }))
            } else {
                None
            }
        } else {
            None
        };

        Self {
            branch_id,
            expiry_height,
            vin,
            vout,
            inputs_utxo: inputs,
            orchard,
            recipient_address,
            pq_input_script_len: None,
        }
    }

    pub fn extract_tx_bytes_with_sign(self) -> Vec<u8> {
        self.get_zcash_tx()
            .encode()
            .unwrap_or_else(|_| env::panic_str("ERR_TX_ENCODE: failed to encode Zcash transaction"))
    }

    pub fn get_zcash_tx(self) -> Transaction {
        self.build_zcash_tx()
    }

    fn build_zcash_tx(&self) -> Transaction {
        let (legacy_vout, pq_vout) = split_outputs(&self.vout);
        let (legacy_vin, pq_vin) = split_inputs(&self.vin, &self.inputs_utxo);
        if !pq_vout.is_empty() || !pq_vin.is_empty() {
            require!(
                self.orchard.is_none(),
                "ERR_PQ_WITH_SHIELDED: post-quantum coins cannot be combined with a shielded output"
            );
            let bundle = zcash_transparent::bundle::Bundle::from_parts(
                legacy_vin,
                legacy_vout,
                pq_vin,
                pq_vout,
                Authorized,
            );
            let input_values: Vec<Zatoshis> =
                self.inputs_utxo.iter().map(|coin| coin.value()).collect();
            let inner_tx =
                WrappedTransaction::to_v7_tx::<zcash_primitives::transaction::Authorized>(
                    self.branch_id,
                    self.expiry_height,
                    bundle,
                    &input_values,
                )
                .freeze()
                .near_expect("ERR_TX_FREEZE: failed to freeze Zcash transaction data");
            return Transaction { inner_tx };
        }

        let transparent_bundle = zcash_transparent::bundle::Bundle::from_legacy_parts(
            self.vin.clone(),
            legacy_vout,
            Authorized,
        );

        let branch_id = self.branch_id;
        let expiry = BlockHeight::from(self.expiry_height);
        let shielded = self.orchard.as_ref().map(|b| b.bundle.clone());

        // Post-NU6.3 v5 stays consensus-valid, but adding new value into the
        // Orchard pool is a consensus violation (ZIP 2006), so the shielded
        // bundle must ride in the v6 Ironwood slot; the bridge builds v6 for all
        // Nu6_3 txs to match the sighash path. Pre-NU6.3 keeps v5 + Orchard slot.
        let inner_tx = if is_ironwood(branch_id) {
            TransactionData::from_parts_v6(
                branch_id,
                0,
                expiry,
                Some(transparent_bundle),
                None,     // sapling
                None,     // orchard slot (empty; new value cannot enter Orchard)
                shielded, // ironwood slot
            )
        } else {
            TransactionData::from_parts(
                TxVersion::V5,
                branch_id,
                0,
                expiry,
                Some(transparent_bundle),
                None, // sprout
                None, // sapling
                shielded,
            )
            .near_expect("ERR_TX_BALANCE: invalid transaction value balance")
        }
        .freeze()
        .near_expect("ERR_TX_FREEZE: failed to freeze Zcash transaction data");

        Transaction { inner_tx }
    }

    pub fn get_pending_id(self) -> String {
        self.get_zcash_tx().compute_txid().to_string()
    }

    pub fn get_hash_to_sign(&self, vin: usize) -> [u8; 32] {
        self.get_hashes_to_sign(&[vin])[0]
    }

    /// ZIP-244 sighashes of the given inputs, in the same order. The
    /// transaction data and its txid digests are built once and shared by
    /// all inputs.
    pub fn get_hashes_to_sign(&self, vins: &[usize]) -> Vec<[u8; 32]> {
        // Post-NU6.3 the shielded bundle lives in the Ironwood slot; earlier
        // epochs commit it via the Orchard slot. `to_zcash_tx` picks the slot.
        let tx_data = WrappedTransaction::to_zcash_tx(
            &self.vin,
            &self.vout,
            &self.inputs_utxo,
            self.expiry_height,
            self.branch_id,
            self.orchard.as_ref().map(|b| b.bundle.clone()),
        );
        // A withdrawal paying a post-quantum (Bonsai) recipient is v7, which signs
        // the ZIP 248 variant-0 digest. The bridge's inputs stay legacy ECDSA, so
        // only the digest changes.
        if tx_data.version() == TxVersion::V7 {
            let sighash = V7SighashData::from_authorizing_context(&tx_data, &())
                .near_expect("ERR_TX_DIGEST: failed to digest Zcash transaction");
            return vins
                .iter()
                .map(|&index| {
                    *sighash
                        .signature_hash(&V7SignatureContext::Transparent { index })
                        .near_expect("ERR_SIGHASH: failed to compute sighash")
                        .as_ref()
                })
                .collect();
        }
        let precomputed = PrecomputedSighashData::new(tx_data, &())
            .near_expect("ERR_TX_DIGEST: failed to digest Zcash transaction");
        let transparent_bundle = precomputed
            .tx()
            .transparent_bundle()
            .near_expect("ERR_NO_TRANSPARENT_BUNDLE: missing transparent bundle");

        vins.iter()
            .map(|&vin| {
                let script = self.inputs_utxo[vin].script_pubkey();
                let sig_input = zcash_primitives::transaction::sighash::SignableInput::Transparent(
                    zcash_transparent::sighash::SignableInput::from_parts(
                        transparent_bundle,
                        SighashType::ALL,
                        vin,
                        script,
                        script,
                        self.inputs_utxo[vin].value(),
                    )
                    .unwrap_or_else(|_| env::panic_str("ERR_SIGNABLE_INPUT: invalid input index")),
                );
                *precomputed
                    .signature_hash(&sig_input)
                    .unwrap_or_else(|_| env::panic_str("ERR_SIGHASH: failed to compute sighash"))
                    .as_ref()
            })
            .collect()
    }

    pub fn save_signature(
        &mut self,
        sign_index: usize,
        signature: SignatureResponse,
        public_key: bitcoin::secp256k1::PublicKey,
    ) {
        let script_sig = bitcoin::script::Builder::new()
            .push_slice(signature.to_btc_signature().serialize())
            .push_key(&bitcoin::PublicKey::new(public_key))
            .into_script();

        let prevout = self.vin[sign_index].prevout().clone();
        let sequence = self.vin[sign_index].sequence();
        self.vin[sign_index] =
            ZcashTxIn::from_parts(prevout, Script(Code(script_sig.to_bytes())), sequence);
    }

    pub fn get_min_fee(&self) -> Zatoshis {
        if let Some(script_len) = self.pq_input_script_len {
            return self.pq_min_fee(script_len);
        }
        let action_count = self
            .orchard
            .as_ref()
            .map(|orchard| orchard.bundle.actions().len())
            .unwrap_or(0);

        let (orchard_action_count, ironwood_action_count) = if is_ironwood(self.branch_id) {
            (0, action_count)
        } else {
            (action_count, 0)
        };

        zip317_min_fee(
            self.vin.len(),
            self.vout.iter().map(output_size).collect(),
            orchard_action_count,
            ironwood_action_count,
        )
    }

    /// ZIP 317 for a transaction whose inputs are all committee coins: one action for each
    /// 800 bytes of an input with signatures, or 160 bytes of one without. From NU9, inputs
    /// at the same address can share the first one's signatures.
    fn pq_min_fee(&self, script_len: usize) -> Zatoshis {
        const MARGINAL_FEE: u64 = 5_000;
        const GRACE_ACTIONS: usize = 2;
        const OUTPUT_BYTES_PER_ACTION: usize = 34;
        // The outpoint, sequence number and sighash type, then the script's length.
        const FIXED_INPUT_BYTES: usize = 42;
        let signed_input =
            FIXED_INPUT_BYTES + 1 + script_len + if script_len < 253 { 0 } else { 4 };
        let count = self.inputs_utxo.len();
        let first = self.inputs_utxo[0].script_pubkey();
        let can_share = cfg!(feature = "demo-chain")
            && count > 1
            && self
                .inputs_utxo
                .iter()
                .all(|coin| coin.script_pubkey() == first);
        let weighted = if can_share {
            signed_input + 5 * (FIXED_INPUT_BYTES + 1) * (count - 1)
        } else {
            signed_input * count
        };
        let outputs: usize = self.vout.iter().map(output_size).sum();
        let actions = weighted
            .div_ceil(800)
            .max(outputs.div_ceil(OUTPUT_BYTES_PER_ACTION))
            .max(GRACE_ACTIONS);
        Zatoshis::from_u64(MARGINAL_FEE * actions as u64).near_expect("ERR_FEE_CALCULATION")
    }

    pub fn get_recipient_address(&self) -> Option<String> {
        self.recipient_address.clone()
    }
}

fn output_size(output: &ZcashTxOut) -> usize {
    match pq_output(output) {
        Some(pq) => pq.serialized_size(),
        None => output.serialized_size(),
    }
}

/// ZIP-317 minimum fee for a transaction with the given structure (`input_count`
/// standard P2PKH inputs, the given transparent output sizes, and Orchard/Ironwood
/// action counts). Height/branch_id do not affect the fee; the caller decides which
/// pool the shielded action count belongs to.
pub(crate) fn zip317_min_fee(
    input_count: usize,
    transparent_output_sizes: Vec<usize>,
    orchard_action_count: usize,
    ironwood_action_count: usize,
) -> Zatoshis {
    zcash_primitives::transaction::fees::zip317::FeeRule::standard()
        .fee_required(
            &zcash_protocol::consensus::MainNetwork,
            BlockHeight::from_u32(0u32),
            vec![InputSize::STANDARD_P2PKH; input_count],
            transparent_output_sizes,
            0, // sapling_input_count
            0, // sapling_output_count
            orchard_action_count,
            ironwood_action_count,
        )
        .near_expect("ERR_FEE_CALCULATION")
}

fn get_branch_id(current_height: u32, config: &Config) -> BranchId {
    config.chain.get_branch_id(current_height)
}

/// Whether transactions at this branch id must be built as v6 with the shielded
/// bundle routed into the Ironwood slot instead of the Orchard slot. NU7 and
/// NU8 inherit the NU6.3 layout.
pub(crate) fn is_ironwood(branch_id: BranchId) -> bool {
    matches!(branch_id, BranchId::Nu6_3 | BranchId::Nu7 | BranchId::Nu8)
}

fn read_u32_le<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u8<R: Read>(r: &mut R) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_string<R: Read>(r: &mut R) -> io::Result<String> {
    let len = read_u64_le(r)? as usize;
    let mut recipient_address_bytes = vec![];

    for _ in 0..len {
        recipient_address_bytes.push(read_u8(r)?);
    }

    String::from_utf8(recipient_address_bytes.to_vec())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn read_u64_le<R: Read>(r: &mut R) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p2pkh(seed: u8) -> Script {
        let mut script = vec![0x76, 0xa9, 0x14];
        script.extend_from_slice(&[seed; 20]);
        script.extend_from_slice(&[0x88, 0xac]);
        Script(Code(script))
    }

    fn psbt(branch_id: BranchId, input_num: usize) -> PsbtWrapper {
        PsbtWrapper {
            branch_id,
            expiry_height: 3_000_000,
            vin: (0..input_num)
                .map(|i| {
                    ZcashTxIn::from_parts(
                        zcash_transparent::bundle::OutPoint::new([i as u8 + 1; 32], i as u32),
                        Script::default(),
                        u32::MAX,
                    )
                })
                .collect(),
            vout: vec![
                ZcashTxOut::new(Zatoshis::from_u64(50_000).unwrap(), p2pkh(0xaa)),
                ZcashTxOut::new(Zatoshis::from_u64(20_000).unwrap(), p2pkh(0xbb)),
            ],
            inputs_utxo: (0..input_num)
                .map(|i| {
                    ZcashTxOut::new(
                        Zatoshis::from_u64(10_000 + i as u64).unwrap(),
                        p2pkh(i as u8),
                    )
                })
                .collect(),
            orchard: None,
            recipient_address: None,
            pq_input_script_len: None,
        }
    }

    /// The previous implementation: transaction data and txid digests rebuilt per input.
    fn hash_rebuilt_per_input(psbt: &PsbtWrapper, vin: usize) -> [u8; 32] {
        let tx_data = WrappedTransaction::to_zcash_tx(
            &psbt.vin,
            &psbt.vout,
            &psbt.inputs_utxo,
            psbt.expiry_height,
            psbt.branch_id,
            psbt.orchard.as_ref().map(|b| b.bundle.clone()),
        );
        let precomputed = PrecomputedSighashData::new(tx_data, &()).unwrap();
        let script = psbt.inputs_utxo[vin].script_pubkey();
        let sig_input = zcash_primitives::transaction::sighash::SignableInput::Transparent(
            zcash_transparent::sighash::SignableInput::from_parts(
                precomputed.tx().transparent_bundle().unwrap(),
                SighashType::ALL,
                vin,
                script,
                script,
                psbt.inputs_utxo[vin].value(),
            )
            .unwrap(),
        );
        *precomputed.signature_hash(&sig_input).unwrap().as_ref()
    }

    #[test]
    fn test_shared_sighashes_match_per_input_sighashes() {
        // v5 (pre-NU6.3) and v6 (NU6.3 and later) transaction formats.
        for branch_id in [BranchId::Nu6_1, BranchId::Nu6_3] {
            let input_num = 7;
            let psbt = psbt(branch_id, input_num);
            let expected: Vec<[u8; 32]> = (0..input_num)
                .map(|vin| hash_rebuilt_per_input(&psbt, vin))
                .collect();

            let all: Vec<usize> = (0..input_num).collect();
            assert_eq!(psbt.get_hashes_to_sign(&all), expected);
            assert_eq!(
                psbt.get_hashes_to_sign(&[5, 1, 3]),
                vec![expected[5], expected[1], expected[3]]
            );
            for (vin, hash) in expected.iter().enumerate() {
                assert_eq!(&psbt.get_hash_to_sign(vin), hash);
            }
            assert_ne!(expected[0], expected[1]);
        }
    }

    /// Same check with an Orchard bundle, whose digest is part of every
    /// transparent sighash.
    #[test]
    fn test_shared_sighashes_match_per_input_sighashes_with_orchard() {
        // Committed v5 fixture (first line: recipient, second line: bundle hex).
        let fixture = include_str!("../../tests/orchard_bundle_cache_170000.txt");
        let bundle = hex::decode(fixture.lines().nth(1).unwrap().trim()).unwrap();
        let branch_id = BranchId::Nu6_1;
        let input_num = 7;

        let mut psbt = psbt(branch_id, input_num);
        let without_orchard = psbt.get_hashes_to_sign(&[0]);
        psbt.orchard = orchard_policy::extract_orchard_bundle(Some(bundle), branch_id).unwrap();
        assert!(psbt.has_orchard_bundle());

        let expected: Vec<[u8; 32]> = (0..input_num)
            .map(|vin| hash_rebuilt_per_input(&psbt, vin))
            .collect();
        let all: Vec<usize> = (0..input_num).collect();
        assert_eq!(psbt.get_hashes_to_sign(&all), expected);
        assert_eq!(
            psbt.get_hashes_to_sign(&[5, 1, 3]),
            vec![expected[5], expected[1], expected[3]]
        );
        // The bundle changes the sighash.
        assert_ne!(expected[0], without_orchard[0]);
    }

    fn hex_hashes(psbt: &PsbtWrapper) -> Vec<String> {
        psbt.get_hashes_to_sign(&[0, 1])
            .iter()
            .map(hex::encode)
            .collect()
    }

    /// The Ironwood bundle of the committed v6 mainnet fixture, carried by a
    /// withdrawal-shaped PSBT.
    fn psbt_with_ironwood(branch_id: BranchId) -> PsbtWrapper {
        let tx = WrappedTransaction::decode(
            include_bytes!("../../tests/data/zcash_shielded_deposit_tx_large.bin"),
            &crate::network::Chain::ZcashMainnet,
        )
        .unwrap();
        let mut psbt = psbt(branch_id, 2);
        psbt.orchard = Some(ParsedOrchardBundle {
            bundle: tx.inner_tx.ironwood_bundle().unwrap().clone(),
            output: OrchardOutput {
                amount: 1,
                recipient_addr: [7u8; ORCHARD_RAW_ADDRESS_SIZE],
            },
        });
        psbt
    }

    /// Sighashes, txids and storage keys recorded with zcash_primitives 0.31,
    /// before the NU8 dependency bump. Chain Signatures signs these sighashes,
    /// so a dependency bump must not move any of them.
    #[test]
    fn test_sighashes_match_values_before_nu8_bump() {
        let cases = [
            (
                BranchId::Nu6_1,
                [
                    "8f00c3ce0d091a70bf3e988903f136a308460f767fd701cead493a16194fbfb0",
                    "5e98975c194bb1e70a20b46c872847753dfa2f6ff1e98972664b089c804c0a2f",
                ],
                "e689d1e18a9b1b0572ecd24aca9675cb4aad6f50cce6208b6ecb5330a42901c6",
            ),
            (
                BranchId::Nu6_3,
                [
                    "3f2b2f3adcb090492f3eda558f122561f24a36ce44c5de50f5f4119c945b2c9e",
                    "8da63154eec08373af5f3318760fa832e4921c810446dbb25b2cf08406eab049",
                ],
                "77f0ab0b446426b40b733718e93c1d9628114b712e75d219cabdf1ccf611eac6",
            ),
            (
                BranchId::Nu7,
                [
                    "01be96f68ae92f6d36aabc96e3ac18b43e376db59d6437befdecf945fb63ce85",
                    "d1c6155aad65562c7b50048f13b2b4d45d45cba41cd759f053ff9842519ed363",
                ],
                "972b947e8ccbe125aa7e682d6550c42aff5fa48c53042e4967a22d232e2edefa",
            ),
        ];
        for (branch_id, sighashes, txid) in cases {
            assert_eq!(hex_hashes(&psbt(branch_id, 2)), sighashes, "{branch_id:?}");
            assert_eq!(psbt(branch_id, 2).get_pending_id(), txid, "{branch_id:?}");
        }

        // v5 with an Orchard bundle.
        let fixture = include_str!("../../tests/orchard_bundle_cache_170000.txt");
        let bundle = hex::decode(fixture.lines().nth(1).unwrap().trim()).unwrap();
        let mut orchard = psbt(BranchId::Nu6_1, 2);
        orchard.orchard =
            orchard_policy::extract_orchard_bundle(Some(bundle), BranchId::Nu6_1).unwrap();
        assert_eq!(
            hex_hashes(&orchard),
            [
                "785fa37e41df38bc91e3a4e18097c7de454d11adaf6167815315eb73015a6c3f",
                "9ce3c068749e70d640d1fbfb5633303bae649e5ccfd460e5fbc45e51f4e46cbc",
            ]
        );
        assert_eq!(
            orchard.get_pending_id(),
            "bfa4f118a0a645ac7e4e2e72c994faa76a37453e19b5a93f577d856b1413e83f"
        );

        // v6 with an Ironwood bundle.
        let ironwood_cases = [
            (
                BranchId::Nu6_3,
                [
                    "0eacb18d5de7f53d03fdb99b3657959cf7efcdd52515e57454a06a5e15ea2a43",
                    "e6ff26d06007f3ae58c720c9e2beb409068db3d8b708765d52b94223a7570af1",
                ],
                "54afb8803c12a89558400d87e95924cbb5eccd84d7f6cee4787a67a7ae2e58c2",
                "0596a1b8f15b2529441ba659b1a718f17ee54707be40bc20b5395863b5464475",
            ),
            (
                BranchId::Nu7,
                [
                    "ca41f36ae478cf73da22dacf0b750b2a15622fea65a1df2e0113de4a12ddc089",
                    "586757d1c21a087f68b3ea4dc85d12b290581ed5fb5034821ba4cbe23f4ce3e1",
                ],
                "222fa631f63148e3e444677f81cff8892a755772f153251428e3d21a5c7bb66f",
                "7e9d0738f958d0e553f357d6f706d4e02fe7b5e8712c9ed65a79ab43d93d0ab8",
            ),
        ];
        for (branch_id, sighashes, psbt_sha, txid) in ironwood_cases {
            let psbt = psbt_with_ironwood(branch_id);
            assert_eq!(hex_hashes(&psbt), sighashes, "{branch_id:?}");
            assert_eq!(
                hex::encode(env::sha256(psbt.to_bytes())),
                psbt_sha,
                "{branch_id:?}"
            );
            assert_eq!(psbt.get_pending_id(), txid, "{branch_id:?}");
        }

        // Storage keys show the txid in its reversed (RPC) byte order.
        let mut psbt = psbt(BranchId::Nu7, 1);
        psbt.vin[0] = ZcashTxIn::from_parts(
            zcash_transparent::bundle::OutPoint::new(core::array::from_fn(|i| i as u8), 3),
            Script::default(),
            u32::MAX,
        );
        assert_eq!(
            psbt.get_utxo_storage_keys(),
            ["1f1e1d1c1b1a191817161514131211100f0e0d0c0b0a09080706050403020100@3"]
        );
    }

    /// NU8 keeps the NU7 transaction shape (v6, shielded value in the Ironwood
    /// slot) and only changes the consensus branch id, which every sighash and
    /// txid commits to.
    #[test]
    fn test_nu8_psbt() {
        for (nu7, nu8) in [
            (psbt(BranchId::Nu7, 2), psbt(BranchId::Nu8, 2)),
            (
                psbt_with_ironwood(BranchId::Nu7),
                psbt_with_ironwood(BranchId::Nu8),
            ),
        ] {
            assert_ne!(
                nu7.get_hashes_to_sign(&[0, 1]),
                nu8.get_hashes_to_sign(&[0, 1])
            );

            let restored = PsbtWrapper::deserialize(&nu8.serialize());
            assert_eq!(restored.branch_id, BranchId::Nu8);
            assert_eq!(restored.to_bytes(), nu8.to_bytes());
            assert_eq!(
                restored.get_hashes_to_sign(&[0, 1]),
                nu8.get_hashes_to_sign(&[0, 1])
            );

            let tx = nu8.get_zcash_tx();
            assert_eq!(tx.inner_tx.version(), TxVersion::V6);
            assert_eq!(tx.inner_tx.consensus_branch_id(), BranchId::Nu8);
            assert!(tx.inner_tx.orchard_bundle().is_none());
            let encoded = tx.encode().unwrap();
            let decoded =
                WrappedTransaction::decode(&encoded, &crate::network::Chain::ZcashTestnet).unwrap();
            assert_eq!(decoded.inner_tx.consensus_branch_id(), BranchId::Nu8);
            assert_eq!(decoded.compute_txid(), tx.compute_txid());
        }
    }

    /// A withdrawal paying a Bonsai recipient: the first output carries the
    /// recipient's PQ output script, the second is legacy change.
    fn bonsai_psbt(branch_id: BranchId) -> PsbtWrapper {
        let mut psbt = psbt(branch_id, 2);
        let mut script = crate::network::PQ_OUTPUT_SCRIPT_PREFIX.to_vec();
        script.push(0x01); // Bonsai
        script.extend_from_slice(&[0x5a; 32]);
        // Inputs total 20_001; v7 rejects outputs that exceed them.
        psbt.vout[0] = ZcashTxOut::new(Zatoshis::from_u64(12_000).unwrap(), Script(Code(script)));
        psbt.vout[1] = ZcashTxOut::new(Zatoshis::from_u64(5_000).unwrap(), p2pkh(0xbb));
        psbt
    }

    #[test]
    fn test_bonsai_output_builds_v7() {
        let psbt = bonsai_psbt(BranchId::Nu8);
        let hashes = psbt.get_hashes_to_sign(&[0, 1]);
        assert_ne!(hashes[0], hashes[1]);

        let tx = bonsai_psbt(BranchId::Nu8).get_zcash_tx();
        assert_eq!(tx.inner_tx.version(), TxVersion::V7);
        let bundle = tx.inner_tx.transparent_bundle().unwrap();
        assert_eq!(bundle.vout().len(), 1, "change stays a legacy output");
        assert_eq!(bundle.pq_outputs().len(), 1);
        assert_eq!(bundle.pq_outputs()[0].value().into_u64(), 12_000);

        // `output()` lists legacy outputs first and gives the PQ output back as
        // the script it was requested with.
        let outputs = tx.output();
        assert_eq!(outputs.len(), 2);
        assert_eq!(
            outputs[0].script_pubkey.as_bytes(),
            psbt.vout[1].script_pubkey().0 .0
        );
        assert_eq!(
            outputs[1].script_pubkey.as_bytes(),
            psbt.vout[0].script_pubkey().0 .0
        );

        let encoded = tx.encode().unwrap();
        let decoded =
            WrappedTransaction::decode(&encoded, &crate::network::Chain::ZcashTestnet).unwrap();
        assert_eq!(decoded.compute_txid(), tx.compute_txid());
        assert_eq!(
            bonsai_psbt(BranchId::Nu8).get_pending_id(),
            tx.compute_txid().to_string()
        );
    }

    /// The digests sent to Chain Signatures must be the ones a validator
    /// computes from the final signed transaction, or the signatures fail.
    #[test]
    fn test_bonsai_sighash_matches_signed_transaction() {
        use zcash_transparent::sighash::TransparentSigningContext;

        let mut psbt = bonsai_psbt(BranchId::Nu8);
        let hashes = psbt.get_hashes_to_sign(&[0, 1]);
        for vin in 0..psbt.vin.len() {
            let prevout = psbt.vin[vin].prevout().clone();
            psbt.vin[vin] = ZcashTxIn::from_parts(prevout, Script(Code(vec![0x51; 107])), u32::MAX);
        }
        let coins: Vec<_> = psbt
            .vin
            .iter()
            .map(|txin| txin.prevout().clone())
            .zip(psbt.inputs_utxo.iter().cloned())
            .collect();
        let signed = psbt.get_zcash_tx();
        let validator = V7SighashData::from_transaction(
            &signed.inner_tx,
            &(),
            &TransparentSigningContext::new(coins, vec![]),
        )
        .unwrap();
        for (index, hash) in hashes.iter().enumerate() {
            assert_eq!(
                validator
                    .signature_hash(&V7SignatureContext::Transparent { index })
                    .unwrap()
                    .as_ref(),
                hash
            );
        }
    }

    #[test]
    #[should_panic(expected = "ERR_PQ_OUTPUT_BEFORE_NU8")]
    fn test_bonsai_output_rejected_before_nu8() {
        bonsai_psbt(BranchId::Nu7).get_hashes_to_sign(&[0]);
    }
}
