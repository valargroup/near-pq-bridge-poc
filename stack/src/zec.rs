//! Zcash v7 transactions that spend and create post-quantum (PQ) outputs.
//!
//! Common's builder takes only the plain threshold script, and a deposit address puts a tag
//! in front of it, so these transactions are put together from their parts.
use sha2::{Digest, Sha256};
use zcash_primitives::transaction::{
    Authorization, Authorized, Transaction, TransactionData,
    fees::zip317::FeeRule,
    pq::{zip317_pq_inputs_fee, zip317_shared_pq_inputs_fee},
    sighash::V7SignatureHashes,
    v7::{PqParts, PqSighashVariant, PqTxIn, PqTxOut, V7Fields, ValueDeltas},
};
use zcash_protocol::{
    consensus::{BlockHeight, BranchId},
    value::{ZatBalance, Zatoshis},
};
use zcash_script::script::Code;
use zcash_transparent::{
    address::Script,
    bundle::{self, Authorized as Signed, Bundle, OutPoint, TxIn, TxOut},
    pq::{
        ParameterSet, bonsai,
        output::{SIGNING_CONTEXT, commitment_to},
        threshold::Threshold,
    },
    sighash::TransparentAuthorizingContext,
};

use crate::{Res, text};

const BONSAI: ParameterSet = ParameterSet::Bonsai;
const OP_DROP: u8 = 0x75;

/// The Bonsai keys and the threshold rule of one committee.
#[derive(Clone)]
pub struct Committee(Threshold);

impl Committee {
    pub fn new(required: usize, keys: &[[u8; 40]]) -> Res<Self> {
        Threshold::sorted(BONSAI, required, keys.iter().map(|k| &k[..]))
            .map(Self)
            .map_err(text)
    }

    /// The script an address commits to: the threshold rule, after the deposit tag if the
    /// address has one. The tag has no effect on who can spend.
    pub fn body(&self, tag: Option<&[u8; 32]>) -> Vec<u8> {
        let rule = self.0.body().0;
        match tag {
            None => rule,
            Some(tag) => [&[32], &tag[..], &[OP_DROP], &rule].concat(),
        }
    }

    pub fn commitment(&self, tag: Option<&[u8; 32]>) -> [u8; 32] {
        commitment_to(&self.body(tag))
    }

    pub fn required(&self) -> usize {
        self.0.required()
    }

    /// The input script with these signatures, given as (public key, signature).
    pub fn input_script(
        &self,
        tag: Option<&[u8; 32]>,
        signatures: &[(Vec<u8>, Vec<u8>)],
    ) -> Vec<u8> {
        let mut script = Vec::new();
        // The first key's signature is on top of the stack, so it is pushed last.
        let keys: Vec<_> = self.0.keys().collect();
        for key in keys.into_iter().rev() {
            let signature = signatures.iter().find(|(k, _)| k == key);
            push(&mut script, signature.map_or(&[], |(_, s)| s));
        }
        push(&mut script, &self.body(tag));
        script
    }

    /// The length of an input script with the required number of signatures.
    pub fn input_script_len(&self, tag: Option<&[u8; 32]>) -> usize {
        let mut pushed_body = Vec::new();
        push(&mut pushed_body, &self.body(tag));
        self.0.keys().len() - self.required()
            + self.required() * (3 + bonsai::SIGNATURE_BYTES)
            + pushed_body.len()
    }
}

fn push(script: &mut Vec<u8>, bytes: &[u8]) {
    match bytes.len() {
        0 => script.push(0),
        n @ 1..=75 => script.push(n as u8),
        n @ 76..=255 => script.extend([0x4c, n as u8]),
        n => {
            let n = u16::try_from(n).expect("an item is under 64 KiB");
            script.push(0x4d);
            script.extend(n.to_le_bytes());
        }
    }
    script.extend(bytes);
}

/// The commitment of an ordinary wallet's address, with one key.
pub fn single_key(key: &[u8; 40]) -> Res<[u8; 32]> {
    zcash_transparent::pq::single_key::commitment(BONSAI, key).map_err(text)
}

/// The tag of a deposit address: the SHA-256 of the message that says whom it credits.
pub fn deposit_tag(message: &[u8]) -> [u8; 32] {
    Sha256::digest(message).into()
}

/// A PQ coin on the chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coin {
    /// In internal byte order, the reverse of how a transaction ID is printed.
    pub txid: [u8; 32],
    pub index: u32,
    pub value: u64,
    pub commitment: [u8; 32],
}

/// A PQ output to create.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Payment {
    pub value: u64,
    pub commitment: [u8; 32],
}

fn pq_out(value: u64, commitment: [u8; 32]) -> Res<PqTxOut> {
    let value = Zatoshis::from_u64(value).map_err(text)?;
    Ok(PqTxOut::new(value, BONSAI, commitment))
}

/// Marks a transaction with no signatures and no legacy inputs, which is what the library
/// needs to know before it computes signing digests.
#[derive(Debug)]
pub struct NoSignatures;

impl bundle::Authorization for NoSignatures {
    type ScriptSig = ();
}

impl TransparentAuthorizingContext for NoSignatures {
    fn input_amounts(&self) -> Vec<Zatoshis> {
        vec![]
    }

    fn input_scriptpubkeys(&self) -> Vec<Script> {
        vec![]
    }
}

impl Authorization for NoSignatures {
    type TransparentAuth = Self;
    type SaplingAuth = <Authorized as Authorization>::SaplingAuth;
    type OrchardAuth = <Authorized as Authorization>::OrchardAuth;
}

/// A transaction whose PQ inputs are not signed yet.
pub struct Unsigned {
    data: TransactionData<NoSignatures>,
    coins: Vec<PqTxOut>,
    shared: bool,
}

impl Unsigned {
    /// Spends `coins` into `payments`. What is left over is the fee. With `shared`, one
    /// authorization covers every input.
    pub fn new(coins: &[Coin], payments: &[Payment], expiry: u32, shared: bool) -> Res<Self> {
        let inputs = coins
            .iter()
            .map(|c| {
                let prevout = OutPoint::new(c.txid, c.index);
                PqTxIn::from_parts(prevout, (), u32::MAX)
            })
            .collect();
        let spent = coins
            .iter()
            .map(|c| pq_out(c.value, c.commitment))
            .collect::<Res<Vec<_>>>()?;
        let total = coins.iter().map(|c| c.value).sum();
        Ok(Self {
            data: assemble(None, inputs, payments, total, expiry, shared)?,
            coins: spent,
            shared,
        })
    }

    /// The transaction ID, which signatures do not change.
    pub fn txid(&self) -> Res<[u8; 32]> {
        Ok(*self.finish(vec![])?.txid().as_ref())
    }

    /// What signers sign: one digest for each input, or a single one when they share.
    pub fn digests(&self) -> Res<Vec<[u8; 32]>> {
        let hashes = V7SignatureHashes::new(&self.data, &self.coins).map_err(text)?;
        if self.shared {
            let hash = hashes.shared_pq_signature_hash().map_err(text)?;
            return Ok(vec![*hash.as_ref()]);
        }
        (0..self.coins.len())
            .map(|index| {
                let hash = hashes.pq_signature_hash(index);
                Ok(*hash.map_err(text)?.as_ref())
            })
            .collect()
    }

    /// Adds the input scripts, one for each digest, and returns the transaction.
    pub fn finish(&self, scripts: Vec<Vec<u8>>) -> Res<Transaction> {
        let parts = self.data.pq_parts().ok_or("no PQ inputs")?;
        let mut scripts = scripts.into_iter();
        let inputs = parts
            .inputs()
            .iter()
            .map(|i| {
                let script = Script(Code(scripts.next().unwrap_or_default()));
                PqTxIn::from_parts(i.prevout().clone(), script, i.sequence())
            })
            .collect();
        let parts = PqParts::from_parts(inputs, parts.outputs().to_vec())
            .with_sighash_variant(parts.sighash_variant());
        TransactionData::<Authorized>::from_parts_v7_with_pq(
            self.data.transaction_branch(),
            self.data.lock_time(),
            self.data.expiry_height(),
            None,
            None,
            None,
            None,
            self.data.v7_fields().ok_or("not a v7 transaction")?.clone(),
            Some(parts),
        )
        .map_err(text)?
        .freeze()
        .map_err(text)
    }

    /// What the consensus signature check says, without a node.
    pub fn check(&self, tx: &Transaction) -> Res<()> {
        let prepared = tx
            .prepare_pq_inputs(&[], &self.coins)
            .map_err(|e| e.to_string())?;
        prepared
            .verify_all()
            .map_err(|(i, e)| format!("input {i}: {e}"))
    }
}

fn assemble<A: Authorization>(
    legacy: Option<Bundle<A::TransparentAuth>>,
    inputs: Vec<PqTxIn<A::TransparentAuth>>,
    payments: &[Payment],
    total: u64,
    expiry: u32,
    shared: bool,
) -> Res<TransactionData<A>> {
    let paid: u64 = payments.iter().map(|p| p.value).sum();
    let fee = total
        .checked_sub(paid)
        .ok_or("the payments exceed the coins")?;
    let fee = ZatBalance::from_i64(fee as i64).map_err(text)?;
    let mut fields = V7Fields::default();
    fields.value_deltas = ValueDeltas::default();
    fields.value_deltas.transparent = fee;
    fields.value_deltas.fee = -fee;
    let outputs = payments
        .iter()
        .map(|p| pq_out(p.value, p.commitment))
        .collect::<Res<Vec<_>>>()?;
    let mut parts = PqParts::from_parts(inputs, outputs);
    if shared {
        parts = parts.with_sighash_variant(PqSighashVariant::Shared);
    }
    TransactionData::from_parts_v7_with_pq(
        BranchId::Nu9,
        0,
        BlockHeight::from_u32(expiry),
        legacy,
        None,
        None,
        None,
        fields,
        Some(parts),
    )
    .map_err(text)
}

/// The coins an encoded transaction spends, what it pays, and its expiry height. Fails if
/// any part of it is not a PQ input or output.
pub type Effects = (Vec<([u8; 32], u32)>, Vec<Payment>, u32);
pub fn effects(bytes: &[u8]) -> Res<Effects> {
    let tx = Transaction::read(bytes, BranchId::Nu9).map_err(text)?;
    if tx.transparent_bundle().is_some() {
        return Err("the transaction has legacy inputs or outputs".to_owned());
    }
    let parts = tx.pq_parts().ok_or("the transaction has no PQ inputs")?;
    let inputs = parts.inputs().iter().map(PqTxIn::prevout);
    let outputs = parts.outputs().iter().map(|o| Payment {
        value: o.value().into_u64(),
        commitment: *o.commitment(),
    });
    Ok((
        inputs.map(|o| (*o.hash(), o.n())).collect(),
        outputs.collect(),
        tx.expiry_height().into(),
    ))
}

pub fn encode(tx: &Transaction) -> Res<Vec<u8>> {
    let mut bytes = Vec::new();
    tx.write(&mut bytes).map_err(text)?;
    Ok(bytes)
}

/// The output script of the address whose coins anyone can spend: P2SH of `OP_TRUE`.
pub const ANYONE: [u8; 23] = [
    0xa9, 0x14, 0xda, 0x17, 0x45, 0xe9, 0xb5, 0x49, 0xbd, 0x0b, 0xfa, 0x1a, 0x56, 0x99, 0x71, 0xc7,
    0x7e, 0xba, 0x30, 0xcd, 0x5a, 0x4b, 0x87,
];

/// Pays `payments` from a coin that anyone can spend, which only a private chain has.
/// The rest goes back to the same kind of coin, output 0. Returns the transaction and the
/// value of that output.
pub fn fund(
    (txid, index, value): ([u8; 32], u32, u64),
    payments: &[Payment],
    expiry: u32,
) -> Res<(Transaction, u64)> {
    // Pushes the one-byte script OP_TRUE, which the coin's address commits to.
    let unlock = Script(Code(vec![0x01, 0x51]));
    let fee = 5_000 * (4 + 2 * payments.len() as u64);
    let paid: u64 = payments.iter().map(|p| p.value).sum();
    let change = value
        .checked_sub(paid + fee)
        .ok_or("the coin is too small")?;
    let output = TxOut::new(
        Zatoshis::from_u64(change).map_err(text)?,
        Script(Code(ANYONE.to_vec())),
    );
    let legacy = Bundle {
        vin: vec![TxIn::from_parts(
            OutPoint::new(txid, index),
            unlock,
            u32::MAX,
        )],
        vout: vec![output],
        authorization: Signed,
    };
    let tx = assemble::<Authorized>(
        Some(legacy),
        vec![],
        payments,
        value - change,
        expiry,
        false,
    )?
    .freeze()
    .map_err(text)?;
    Ok((tx, change))
}

/// The address of a PQ output, as a testnet Unified Address.
pub fn address(commitment: [u8; 32]) -> Res<String> {
    use zcash_address::{
        ToAddress, ZcashAddress,
        unified::{self, Encoding, PqReceiver, PqScheme, Receiver, Revision, Uitem},
    };
    let receiver = PqReceiver::new(PqScheme::Bonsai, commitment);
    let items = vec![Uitem::Data(Receiver::PqTransparent(receiver))];
    let address = unified::Address::try_from_items(Revision::R2, items).map_err(text)?;
    Ok(ZcashAddress::from_unified(zcash_protocol::consensus::NetworkType::Test, address).encode())
}

/// How the bridge contract writes a PQ output's script.
pub fn output_script(commitment: &[u8; 32]) -> String {
    format!("042101{}", hex::encode(commitment))
}

/// A transaction ID as people print it, from the order used inside transactions, and back.
pub fn show(mut txid: [u8; 32]) -> String {
    txid.reverse();
    hex::encode(txid)
}

pub fn parse_id(id: &str) -> Res<[u8; 32]> {
    let bytes = hex::decode(id).map_err(text)?;
    let mut bytes: [u8; 32] = bytes.try_into().map_err(|_| "not a 32-byte ID")?;
    bytes.reverse();
    Ok(bytes)
}

/// The standard fee for spending `count` coins with input scripts of `script_len` bytes
/// into `outputs` PQ outputs.
pub fn fee(count: usize, script_len: usize, outputs: usize, shared: bool) -> Res<u64> {
    let rule = FeeRule::standard();
    let fee = if shared {
        zip317_shared_pq_inputs_fee(&rule, count, script_len, [], outputs)
    } else {
        zip317_pq_inputs_fee(&rule, count, script_len, [], outputs)
    };
    Ok(fee.map_err(text)?.into_u64())
}

/// Signs a digest with a Bonsai key.
pub fn sign(key: &bonsai::SigningKey, digest: &[u8; 32]) -> Res<Vec<u8>> {
    key.sign(digest, SIGNING_CONTEXT).map_err(text)
}
