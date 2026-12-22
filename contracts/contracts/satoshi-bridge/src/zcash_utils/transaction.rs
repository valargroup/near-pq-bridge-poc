use crate::near_expect::NearExpect;
use crate::network;
use bitcoin::hashes::Hash;
use bitcoin::{absolute, ScriptBuf, TxOut, Txid};
use near_sdk::require;
use zcash_primitives::transaction::{Transaction as ZCashTransaction, TransactionData, TxVersion};
use zcash_protocol::consensus::{BlockHeight, BranchId};
use zcash_protocol::value::{ZatBalance, Zatoshis};
use zcash_transparent::address::Script;
use zcash_transparent::bundle::pq::{Commitment, Scheme};
use zcash_transparent::bundle::{Authorized, Bundle, OutPoint, TxIn};
use zcash_transparent::sighash::TransparentAuthorizingContext;

pub type ZcashTxOut = zcash_transparent::bundle::TxOut<Zatoshis>;
pub type PqInput = zcash_transparent::bundle::pq::Input<Authorized>;
pub type PqOutput = zcash_transparent::bundle::pq::Output<Zatoshis>;

/// The post-quantum output an output with a PQ output script stands for (see
/// [`network::PQ_OUTPUT_SCRIPT_PREFIX`]), or `None` for a legacy output.
pub fn pq_output(output: &ZcashTxOut) -> Option<PqOutput> {
    let script = &output.script_pubkey().0 .0;
    if script.len() != network::PQ_OUTPUT_SCRIPT_LEN
        || script[..2] != network::PQ_OUTPUT_SCRIPT_PREFIX
    {
        return None;
    }
    let scheme = Scheme::from_byte(script[2]);
    require!(
        scheme == Scheme::BONSAI,
        "ERR_UNSUPPORTED_PQ_SCHEME: only Bonsai PQ outputs are supported"
    );
    let commitment: [u8; 32] = script[3..]
        .try_into()
        .near_expect("ERR_PQ_OUTPUT_SCRIPT: invalid commitment length");
    Some(PqOutput::new(
        output.value(),
        scheme,
        Commitment::from_bytes(commitment),
    ))
}

/// The PQ output script for `output`, the inverse of [`pq_output`].
pub fn pq_output_script(output: &PqOutput) -> ScriptBuf {
    let mut script = network::PQ_OUTPUT_SCRIPT_PREFIX.to_vec();
    script.push(output.scheme().to_byte());
    script.extend_from_slice(output.commitment().as_bytes());
    ScriptBuf::from_bytes(script)
}

/// Splits outputs into legacy outputs and the post-quantum outputs encoded
/// with a PQ output script, each in its original order.
pub fn split_outputs(vout: &[ZcashTxOut]) -> (Vec<ZcashTxOut>, Vec<PqOutput>) {
    let mut legacy = Vec::new();
    let mut pq = Vec::new();
    for output in vout {
        match pq_output(output) {
            Some(output) => pq.push(output),
            None => legacy.push(output.clone()),
        }
    }
    (legacy, pq)
}

/// Splits inputs by the kind of coin they spend. A transaction spends either the coins of
/// a Bonsai committee or ECDSA coins: they are signed in different places.
pub fn split_inputs(
    vin: &[TxIn<Authorized>],
    coins: &[ZcashTxOut],
) -> (Vec<TxIn<Authorized>>, Vec<PqInput>) {
    if !coins.iter().any(|coin| pq_output(coin).is_some()) {
        return (vin.to_vec(), Vec::new());
    }
    require!(
        coins.iter().all(|coin| pq_output(coin).is_some()),
        "ERR_MIXED_INPUTS: committee coins and ECDSA coins cannot be spent together"
    );
    let inputs = vin
        .iter()
        .map(|txin| {
            // Left without signatures, which the transaction ID does not cover.
            PqInput::new(txin.prevout().clone(), Script::default(), txin.sequence())
                .near_expect("ERR_PQ_INPUT: invalid post-quantum input")
        })
        .collect();
    (Vec::new(), inputs)
}

#[derive(Debug)]
pub struct TransparentEffects {
    spent_outputs: Vec<(OutPoint, ZcashTxOut)>,
}

impl zcash_transparent::bundle::Authorization for TransparentEffects {
    type ScriptSig = ();
}

impl TransparentAuthorizingContext<Zatoshis> for TransparentEffects {
    fn spent_outputs<'a>(&'a self) -> impl ExactSizeIterator<Item = (&'a OutPoint, &'a ZcashTxOut)>
    where
        Zatoshis: 'a,
    {
        self.spent_outputs
            .iter()
            .map(|(outpoint, coin)| (outpoint, coin))
    }
}

pub struct TransparentUnauthorized;
impl zcash_primitives::transaction::Authorization for TransparentUnauthorized {
    type TransparentAuth = TransparentEffects;
    type SaplingAuth = sapling_crypto::bundle::Authorized;
    type OrchardAuth = orchard::bundle::Authorized;
}

#[derive(Debug, PartialEq)]
pub struct Transaction {
    pub inner_tx: ZCashTransaction,
}

impl Transaction {
    pub fn compute_txid(&self) -> Txid {
        Txid::from_byte_array(*self.inner_tx.txid().as_ref())
    }

    /// Legacy outputs in order, followed by post-quantum outputs as PQ output
    /// scripts. Legacy positions match their outpoint indices, which is what a
    /// deposit vout or a change UTXO refers to.
    pub fn output(&self) -> Vec<TxOut> {
        let bundle = self
            .inner_tx
            .transparent_bundle()
            .near_expect("ERR_NO_TRANSPARENT_BUNDLE");
        let legacy = bundle.vout().iter().map(|o| bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(o.value().into_u64()),
            script_pubkey: ScriptBuf::from(bitcoin::Script::from_bytes(&o.script_pubkey().0 .0)),
        });
        let pq = bundle.pq_outputs().iter().map(|o| bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(o.value().into_u64()),
            script_pubkey: pq_output_script(o),
        });
        legacy.chain(pq).collect()
    }

    pub fn lock_time(&self) -> absolute::LockTime {
        let lock_time = self.inner_tx.lock_time();
        absolute::LockTime::from_consensus(lock_time)
    }

    pub fn encode(&self) -> Result<Vec<u8>, std::io::Error> {
        let mut buf = Vec::new();
        self.inner_tx.write(&mut buf)?;

        Ok(buf)
    }

    pub fn decode(data: &[u8], _chain: &network::Chain) -> Result<Self, std::io::Error> {
        let mut cursor = std::io::Cursor::new(data);
        // `Transaction::read` reads the branch_id from the tx header for v5, v6
        // and v7 transactions (which is all the bridge ever handles). The explicit
        // `consensus_branch_id` argument only affects legacy v3/v4 parsing, so
        // any post-NU5 variant is a safe placeholder here.
        let tx = ZCashTransaction::read(&mut cursor, BranchId::Nu6_3)?;
        Ok(Self { inner_tx: tx })
    }

    pub fn build_transparent_bundle(
        vin: &[TxIn<Authorized>],
        vout: &[ZcashTxOut],
        coins: &[ZcashTxOut],
    ) -> Bundle<TransparentEffects, Zatoshis> {
        require!(
            vin.len() == coins.len(),
            "ERR_INPUT_COIN_MISMATCH: every input needs the coin it spends"
        );
        require!(
            !vin.is_empty() || !vout.is_empty(),
            "ERR_EMPTY_TRANSPARENT_BUNDLE: no inputs and no outputs"
        );

        let (legacy, pq) = split_outputs(vout);
        for output in &legacy {
            let script = bitcoin::Script::from_bytes(&output.script_pubkey().0 .0);
            require!(
                script.is_p2pkh() || script.is_p2sh(),
                "ERR_UNSUPPORTED_OUTPUT_SCRIPT: only P2PKH and P2SH transparent outputs are supported"
            );
        }

        Bundle::from_parts(
            vin.iter()
                .map(|txin| TxIn::from_parts(txin.prevout().clone(), (), txin.sequence()))
                .collect(),
            legacy,
            Vec::new(),
            pq,
            TransparentEffects {
                spent_outputs: vin
                    .iter()
                    .map(|txin| txin.prevout().clone())
                    .zip(coins.iter().cloned())
                    .collect(),
            },
        )
    }

    pub fn to_zcash_tx(
        vin: &[TxIn<Authorized>],
        vout: &[ZcashTxOut],
        coins: &[ZcashTxOut],
        expiry_height: u32,
        branch_id: BranchId,
        shielded_bundle: Option<orchard::Bundle<orchard::bundle::Authorized, ZatBalance>>,
    ) -> TransactionData<TransparentUnauthorized> {
        let transparent_bundle = Self::build_transparent_bundle(vin, vout, coins);
        if transparent_bundle.has_pq() {
            require!(
                shielded_bundle.is_none(),
                "ERR_PQ_WITH_SHIELDED: a post-quantum output cannot be combined with a shielded output"
            );
            let input_values: Vec<Zatoshis> = coins.iter().map(|coin| coin.value()).collect();
            return Self::to_v7_tx(branch_id, expiry_height, transparent_bundle, &input_values);
        }

        let lock_time = 0;
        let expiry_height = BlockHeight::from_u32(expiry_height);

        // Post-NU6.3 v5 stays consensus-valid (ZIP 229), but shielded value must
        // enter the Ironwood pool (ZIP 2006) and only the v6 format carries an
        // Ironwood bundle, so from Nu6_3 on every bridge tx is built as v6 to keep
        // the sighash and broadcast paths on one format.
        if crate::zcash_utils::psbt_wrapper::is_ironwood(branch_id) {
            TransactionData::from_parts_v6(
                branch_id,
                lock_time,
                expiry_height,
                Some(transparent_bundle),
                None,
                None,
                shielded_bundle,
            )
        } else {
            TransactionData::from_parts(
                TxVersion::V5,
                branch_id,
                lock_time,
                expiry_height,
                Some(transparent_bundle),
                None,
                None,
                shielded_bundle,
            )
            .near_expect("ERR_TX_BALANCE: invalid transaction value balance")
        }
    }

    /// A v7 (ZIP 248) transaction, the only format that carries post-quantum
    /// inputs and outputs. The bridge builds one to pay a Bonsai recipient or to
    /// spend a Bonsai committee's coins. `input_values` are the values of the
    /// coins `bundle`'s inputs spend, legacy inputs first: v7 commits to the
    /// transparent value balance they define.
    pub fn to_v7_tx<A: zcash_primitives::transaction::Authorization>(
        branch_id: BranchId,
        expiry_height: u32,
        bundle: Bundle<A::TransparentAuth, Zatoshis>,
        input_values: &[Zatoshis],
    ) -> TransactionData<A> {
        require!(
            TxVersion::V7.valid_in_branch(branch_id),
            "ERR_PQ_OUTPUT_BEFORE_NU8: post-quantum outputs need NU8"
        );
        require!(
            input_values.len() == bundle.vin().len() + bundle.pq_inputs().len(),
            "ERR_INPUT_COIN_MISMATCH: every input needs the coin it spends"
        );
        let spent: Vec<(OutPoint, Zatoshis)> = bundle
            .vin()
            .iter()
            .map(|txin| txin.prevout())
            .chain(bundle.pq_inputs().iter().map(|txin| txin.prevout()))
            .cloned()
            .zip(input_values.iter().copied())
            .collect();
        let input_total: u64 = input_values.iter().map(|v| v.into_u64()).sum();
        let output_total: u64 = bundle
            .vout()
            .iter()
            .map(|o| o.value().into_u64())
            .chain(bundle.pq_outputs().iter().map(|o| o.value().into_u64()))
            .sum();
        let balance = i64::try_from(input_total)
            .ok()
            .zip(i64::try_from(output_total).ok())
            .and_then(|(input, output)| ZatBalance::from_i64(input - output).ok())
            .near_expect("ERR_TX_BALANCE: invalid transaction value balance");

        TransactionData::from_parts_v7_balanced(
            branch_id,
            0,
            BlockHeight::from_u32(expiry_height),
            balance,
            |outpoint| {
                spent
                    .iter()
                    .find(|(spent, _)| spent == outpoint)
                    .map(|(_, value)| *value)
            },
            Zatoshis::ZERO,
            Some(bundle),
            None,
            None,
            None,
        )
        .near_expect("ERR_TX_BALANCE: invalid transaction value balance")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_script::script::Code;

    fn p2sh_script() -> Vec<u8> {
        let mut s = vec![0xa9, 0x14];
        s.extend_from_slice(&[0x11u8; 20]);
        s.push(0x87);
        s
    }

    fn p2pkh_script() -> Vec<u8> {
        let mut s = vec![0x76, 0xa9, 0x14];
        s.extend_from_slice(&[0x22u8; 20]);
        s.push(0x88);
        s.push(0xac);
        s
    }

    #[test]
    fn transparent_builder_preserves_output_script_pubkey() {
        for script in [p2sh_script(), p2pkh_script()] {
            let vout = vec![ZcashTxOut::new(
                Zatoshis::from_u64(50_000).unwrap(),
                Script(Code(script.clone())),
            )];
            let bundle = Transaction::build_transparent_bundle(&[], &vout, &[]);
            assert_eq!(bundle.vout()[0].script_pubkey().0 .0, script);
        }
    }

    /// Pins the transparent sighash against the digest produced while the
    /// bundle was still assembled by `TransparentBuilder` (via
    /// `SpendInfo::P2pkh`). Dropping that path must not move the sighash, or
    /// every Chain Signatures signature would be made over the wrong payload.
    #[test]
    fn transparent_sighash_matches_the_transparent_builder() {
        // The builder only accepted a coin whose scriptPubKey hashed to the
        // spending pubkey, so the pinned digest is tied to this exact script.
        let pubkey = bitcoin::PublicKey::from_slice(
            &hex::decode("0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
                .unwrap(),
        )
        .unwrap();
        let coin = ZcashTxOut::new(
            Zatoshis::from_u64(100_000).unwrap(),
            Script(Code(
                bitcoin::ScriptBuf::new_p2pkh(&pubkey.pubkey_hash()).to_bytes(),
            )),
        );
        let vin = vec![TxIn::<Authorized>::from_parts(
            zcash_transparent::bundle::OutPoint::new([0x44u8; 32], 1),
            Script::default(),
            u32::MAX,
        )];
        let vout = vec![ZcashTxOut::new(
            Zatoshis::from_u64(90_000).unwrap(),
            Script(Code(p2sh_script())),
        )];

        let tx_data = Transaction::to_zcash_tx(
            &vin,
            &vout,
            std::slice::from_ref(&coin),
            2_000_000,
            BranchId::Nu6,
            None,
        );
        let precomputed =
            zcash_primitives::transaction::sighash::PrecomputedSighashData::new(tx_data, &())
                .unwrap();
        let bundle = precomputed.tx().transparent_bundle().unwrap();
        let sig_input = zcash_primitives::transaction::sighash::SignableInput::Transparent(
            zcash_transparent::sighash::SignableInput::from_parts(
                bundle,
                zcash_transparent::sighash::SighashType::ALL,
                0,
                coin.script_pubkey(),
                coin.script_pubkey(),
                coin.value(),
            )
            .unwrap(),
        );

        let sighash = precomputed.signature_hash(&sig_input).unwrap();
        assert_eq!(
            hex::encode(sighash.as_ref()),
            "3a377cd591fd60bbdf2d1075bb51b661fddeb1182c29f4ac46f5dcc459963b2a",
        );
    }

    #[test]
    #[should_panic(expected = "ERR_UNSUPPORTED_OUTPUT_SCRIPT")]
    fn transparent_builder_rejects_non_transparent_output_script() {
        let mut witness_script = vec![0x00, 0x14];
        witness_script.extend_from_slice(&[0x33u8; 20]);
        let vout = vec![ZcashTxOut::new(
            Zatoshis::from_u64(50_000).unwrap(),
            Script(Code(witness_script)),
        )];
        let _ = Transaction::build_transparent_bundle(&[], &vout, &[]);
    }

    /// Reference ZIP 248 v7 vectors with post-quantum (Bonsai) inputs. A Bonsai
    /// spend is always a v7 transaction, so a deposit funded from a Bonsai
    /// address arrives in this format.
    fn pq_vectors() -> Vec<(String, Vec<u8>, [u8; 32])> {
        let json: near_sdk::serde_json::Value = near_sdk::serde_json::from_str(include_str!(
            "../../tests/data/zip_0248_pq_vectors.json"
        ))
        .unwrap();
        json["vectors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                let txid: [u8; 32] = hex::decode(v["txid"].as_str().unwrap())
                    .unwrap()
                    .try_into()
                    .unwrap();
                (
                    v["name"].as_str().unwrap().to_string(),
                    hex::decode(v["tx"].as_str().unwrap()).unwrap(),
                    txid,
                )
            })
            .collect()
    }

    /// The full-proof deposit path reads only the txid and the legacy outputs.
    /// For a v7 transaction both must match the reference implementation:
    /// the txid is what the light client proves inclusion of, and the legacy
    /// outputs are what a deposit vout indexes.
    #[test]
    fn decodes_v7_transactions_with_pq_inputs() {
        let vectors = pq_vectors();
        assert_eq!(vectors.len(), 2);
        for (name, bytes, txid) in vectors {
            let tx = Transaction::decode(&bytes, &network::Chain::ZcashTestnet)
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(tx.inner_tx.version(), TxVersion::V7, "{name}");
            assert_eq!(tx.inner_tx.consensus_branch_id(), BranchId::Nu8, "{name}");
            assert_eq!(tx.compute_txid().as_byte_array(), &txid, "{name}");

            let bundle = tx.inner_tx.transparent_bundle().unwrap();
            assert!(
                !bundle.pq_inputs().is_empty(),
                "{name}: spends Bonsai coins"
            );
            let outputs = tx.output();
            assert_eq!(
                outputs.len(),
                bundle.vout().len() + bundle.pq_outputs().len(),
                "{name}"
            );
            let (legacy, pq) = outputs.split_at(bundle.vout().len());
            for (output, expected) in pq.iter().zip(bundle.pq_outputs()) {
                assert_eq!(output.value.to_sat(), expected.value().into_u64(), "{name}");
                assert_eq!(output.script_pubkey, pq_output_script(expected), "{name}");
            }
            for (output, expected) in legacy.iter().zip(bundle.vout()) {
                assert_eq!(output.value.to_sat(), expected.value().into_u64(), "{name}");
                assert_eq!(
                    output.script_pubkey.as_bytes(),
                    expected.script_pubkey().0 .0.as_slice(),
                    "{name}"
                );
            }
        }
    }
}
