use anyhow::{bail, ensure, Result};
use aws_lc_rs::signature::{
    KeyPair, PqdsaKeyPair, UnparsedPublicKey, ML_DSA_44, ML_DSA_44_SIGNING,
};
use ed25519_dalek::{
    Signature as Ed25519Signature, SigningKey as Ed25519SigningKey, Verifier, VerifyingKey,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use zeroize::Zeroizing;

pub type Hash = [u8; 32];

/// Challenge window (in blocks) before a claimed job reward or block reward becomes spendable.
/// 720 blocks at the 60 s target is 12 hours.
pub const CHALLENGE_WINDOW: u64 = 720;

/// Minimum value a challenger must put at risk on a job-fraud challenge.
pub const MIN_CHALLENGE_BOND: u64 = 10_000;

/// Fraction of a job fee burned, in basis points (5%).
pub const JOB_FEE_BURN_BPS: u64 = 500;

/// Ed25519 spends are disabled from the first post-genesis block. Keep the
/// verifier only for legacy test vectors and pre-genesis tooling; ML-DSA-44 is
/// the consensus signature.
pub const ED25519_SUNSET_HEIGHT: u64 = 1;

/// ML-DSA-44 encoded key and signature sizes (FIPS 204).
pub const ML_DSA_44_PUBKEY_BYTES: usize = 1312;
pub const ML_DSA_44_SIGNATURE_BYTES: usize = 2420;

/// Default minimum VRAM a paid job advertises (MB).
pub const DEFAULT_MIN_VRAM_MB: u64 = 6_000;

/// Consensus bounds for a paid job that a full node may re-execute.
pub const MAX_JOB_DIM: u32 = 64;
pub const MAX_JOB_LAYERS: u32 = 16;

/// A deterministic multi-layer INT8 compute job payload. The claim carries the
/// payload itself, so block validity never depends on a node-local blob store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeJobPayload {
    pub dim: u32,
    pub layers: u32,
    pub weights_a: Vec<i8>,
    pub input_b: Vec<i8>,
}

impl ComputeJobPayload {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_JOB_DIM).contains(&self.dim),
            "job dimension {} outside 1..={MAX_JOB_DIM}",
            self.dim
        );
        ensure!(
            (1..=MAX_JOB_LAYERS).contains(&self.layers),
            "job layers {} outside 1..={MAX_JOB_LAYERS}",
            self.layers
        );
        let expected = (self.dim as usize)
            .checked_mul(self.dim as usize)
            .ok_or_else(|| anyhow::anyhow!("job dimension overflow"))?;
        ensure!(
            self.weights_a.len() == expected,
            "weights_a length {} != {}",
            self.weights_a.len(),
            expected
        );
        ensure!(
            self.input_b.len() == expected,
            "input_b length {} != {}",
            self.input_b.len(),
            expected
        );
        Ok(())
    }

    pub fn model_hash(&self) -> Hash {
        let mut h = blake3::Hasher::new();
        h.update(b"PRLT-JOB-MODEL-V1");
        h.update(&self.dim.to_le_bytes());
        h.update(&self.layers.to_le_bytes());
        for &v in &self.weights_a {
            h.update(&[v as u8]);
        }
        *h.finalize().as_bytes()
    }

    pub fn input_hash(&self) -> Hash {
        let mut h = blake3::Hasher::new();
        h.update(b"PRLT-JOB-INPUT-V1");
        for &v in &self.input_b {
            h.update(&[v as u8]);
        }
        *h.finalize().as_bytes()
    }
}

/// Compute BLAKE3 hash of a public key (32-byte Ed25519 or 1312-byte ML-DSA-44).
pub fn pubkey_hash(pubkey: &[u8]) -> Hash {
    *blake3::hash(pubkey).as_bytes()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum SigType {
    /// Legacy Ed25519; rejected at consensus heights at or above the sunset height.
    #[default]
    Ed25519,
    /// ML-DSA-44 (FIPS 204), the Pearlite consensus signature.
    MlDsa44,
}

/// A Pearlite signing key. The 32-byte key file format is the ML-DSA seed.
///
/// AWS-LC holds the seed and the expanded key, and wipes both when the last
/// clone is dropped.
#[derive(Clone)]
pub struct SigningKey {
    inner: PqdsaKeyPair,
}

impl SigningKey {
    /// A new key from the operating system's random source.
    pub fn generate() -> Self {
        Self {
            inner: PqdsaKeyPair::generate(&ML_DSA_44_SIGNING)
                .expect("ML-DSA-44 key generation failed"),
        }
    }

    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self {
            inner: PqdsaKeyPair::from_seed(&ML_DSA_44_SIGNING, seed)
                .expect("every 32-byte seed is a valid ML-DSA-44 key"),
        }
    }

    /// The 32-byte seed, for writing a key file.
    ///
    /// The returned array is an ordinary copy: prefer [`SigningKey::to_seed_zeroizing`]
    /// when the caller only needs it briefly, and zeroize it otherwise.
    pub fn to_seed(&self) -> [u8; 32] {
        let seed = self
            .inner
            .seed()
            .expect("keys built by this type keep their seed");
        let mut out = [0u8; 32];
        out.copy_from_slice(seed.as_ref());
        out
    }

    /// The 32-byte seed in a buffer that wipes itself on drop.
    pub fn to_seed_zeroizing(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(self.to_seed())
    }

    pub fn public_key(&self) -> Vec<u8> {
        self.inner.public_key().as_ref().to_vec()
    }

    pub fn address(&self) -> Hash {
        pubkey_hash(&self.public_key())
    }

    /// Sign `digest` with ML-DSA-44 and an empty context string.
    ///
    /// Signing is randomized (the FIPS 204 default), so signing the same digest
    /// twice gives two different valid signatures. The txid covers the
    /// signature: to send a transaction again, resend the signed transaction
    /// instead of signing a new copy.
    pub fn sign(&self, digest: &Hash) -> Vec<u8> {
        let mut signature = vec![0u8; ML_DSA_44_SIGNATURE_BYTES];
        self.inner
            .sign(digest, &mut signature)
            .expect("ML-DSA-44 signing failed");
        signature
    }
}

/// Verify an ML-DSA-44 signature over `message` with an empty context string.
///
/// This is a consensus rule: every node must accept exactly the same encodings.
/// Raw keys and signatures of any other length are rejected, and so are
/// non-canonical hint encodings, which would let a third party change a txid.
pub fn verify_ml_dsa_44(public_key: &[u8], message: &[u8], signature: &[u8]) -> Result<()> {
    ensure!(
        public_key.len() == ML_DSA_44_PUBKEY_BYTES,
        "invalid ML-DSA-44 public key length {}",
        public_key.len()
    );
    ensure!(
        signature.len() == ML_DSA_44_SIGNATURE_BYTES,
        "invalid ML-DSA-44 signature length {}",
        signature.len()
    );
    UnparsedPublicKey::new(&ML_DSA_44, public_key)
        .verify(message, signature)
        .map_err(|_| anyhow::anyhow!("invalid ML-DSA-44 signature"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutPoint {
    pub txid: Hash,
    pub vout: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxInput {
    pub prev_out: OutPoint,
    #[serde(default)]
    pub sig_type: SigType,
    #[serde(default)]
    pub pubkey: Vec<u8>,
    #[serde(default)]
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputLock {
    /// Legacy single-signature Ed25519 lock (unspendable at/after the sunset height).
    PubKeyHash(Hash),
    /// Native post-quantum lock verified with ML-DSA-44 (FIPS 204).
    PqcHash(Hash),
    /// Native compute job escrow locked until claimed by a miner or refunded after expiry.
    JobEscrow {
        model_hash: Hash,
        input_hash: Hash,
        work_units: u64,
        expiry_height: u64,
        buyer_pubkey_hash: Hash,
        /// Minimum worker VRAM the buyer expects for this job (MB).
        #[serde(default = "default_min_vram_mb")]
        min_vram_mb: u64,
    },
    /// Job reward locked for `CHALLENGE_WINDOW` blocks so fraud proofs can slash invalid work.
    ChallengeLocked {
        miner_pubkey_hash: Hash,
        unlock_height: u64,
        job_txid: Hash,
        claimed_output_hash: Hash,
    },
    /// Block reward bonded for `CHALLENGE_WINDOW` blocks so a forged PoUW commitment
    /// can be slashed by anyone who full-verifies the block.
    BlockReward {
        miner_pubkey_hash: Hash,
        unlock_height: u64,
        /// Height of the block whose coinbase created this output (enforced at commit).
        block_height: u64,
    },
}

fn default_min_vram_mb() -> u64 {
    DEFAULT_MIN_VRAM_MB
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxOutput {
    pub amount: u64,
    pub lock: OutputLock,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxKind {
    Coinbase {
        height: u64,
    },
    Transfer,
    JobEscrow,
    JobClaim {
        output_hash: Hash,
        /// BLAKE3 commitment to each layer's output, oldest first. The chain
        /// re-executes the payload and requires every root to match, so a claim
        /// is proved rather than asserted.
        #[serde(default)]
        layer_roots: Vec<Hash>,
        /// The job data itself, bounded by `MAX_JOB_DIM` / `MAX_JOB_LAYERS`.
        /// Carrying it in the claim makes verification deterministic from chain
        /// data alone (no node-local blob dependency).
        payload: ComputeJobPayload,
    },
    JobRefund,
    Challenge {
        /// Layer whose committed output is disputed; `layers - 1` is the final output.
        #[serde(default)]
        layer: u32,
        actual_output_hash: Hash,
    },
    /// Slash a bonded block reward when the referenced block's full PoUW output
    /// commitment is provably forged. Fraud itself is proven by the chain layer
    /// (which can re-execute the GEMM) before this tx is applied.
    BlockChallenge {
        block_height: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transaction {
    pub kind: TxKind,
    pub inputs: Vec<TxInput>,
    pub outputs: Vec<TxOutput>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Value paid to the block producer (coinbase may claim this).
    pub fee: u64,
    /// Value destroyed by consensus (job-fee burn).
    pub burned: u64,
}

/// What a caller proved before a fraud-proof transaction may be applied.
///
/// A `BlockChallenge` or `Challenge` is only valid once the chain layer has
/// re-executed the referenced work and confirmed the mismatch. That used to be
/// two loose booleans, which let a caller assert the verdict (or pass the wrong
/// one of the pair) instead of proving it. The answer now travels as one value
/// with a constructor per predicate, so which work was re-executed is part of
/// the type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FraudVerified {
    block: bool,
    job: bool,
}

impl FraudVerified {
    /// Nothing was re-executed: every challenge is rejected (the `apply_tx`
    /// default).
    pub const fn none() -> Self {
        Self {
            block: false,
            job: false,
        }
    }

    /// The challenged block's commitment was re-executed and proved forged.
    pub const fn block() -> Self {
        Self {
            block: true,
            job: false,
        }
    }

    /// The challenged job claim was re-executed and proved wrong.
    pub const fn job() -> Self {
        Self {
            block: false,
            job: true,
        }
    }

    /// Whether a block commitment was re-executed and proved forged.
    pub const fn block_verified(self) -> bool {
        self.block
    }

    /// Whether a job claim was re-executed and proved wrong.
    pub const fn job_verified(self) -> bool {
        self.job
    }
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_hash(out: &mut Vec<u8>, hash: &Hash) {
    out.extend_from_slice(hash);
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}

fn put_hashes(out: &mut Vec<u8>, hashes: &[Hash]) {
    put_u32(out, hashes.len() as u32);
    for hash in hashes {
        put_hash(out, hash);
    }
}

fn encode_sig_type(out: &mut Vec<u8>, sig_type: SigType) {
    out.push(match sig_type {
        SigType::Ed25519 => 0,
        SigType::MlDsa44 => 1,
    });
}

fn encode_lock(out: &mut Vec<u8>, lock: &OutputLock) {
    match lock {
        OutputLock::PubKeyHash(hash) => {
            out.push(0);
            put_hash(out, hash);
        }
        OutputLock::PqcHash(hash) => {
            out.push(1);
            put_hash(out, hash);
        }
        OutputLock::JobEscrow {
            model_hash,
            input_hash,
            work_units,
            expiry_height,
            buyer_pubkey_hash,
            min_vram_mb,
        } => {
            out.push(2);
            put_hash(out, model_hash);
            put_hash(out, input_hash);
            put_u64(out, *work_units);
            put_u64(out, *expiry_height);
            put_hash(out, buyer_pubkey_hash);
            put_u64(out, *min_vram_mb);
        }
        OutputLock::ChallengeLocked {
            miner_pubkey_hash,
            unlock_height,
            job_txid,
            claimed_output_hash,
        } => {
            out.push(3);
            put_hash(out, miner_pubkey_hash);
            put_u64(out, *unlock_height);
            put_hash(out, job_txid);
            put_hash(out, claimed_output_hash);
        }
        OutputLock::BlockReward {
            miner_pubkey_hash,
            unlock_height,
            block_height,
        } => {
            out.push(4);
            put_hash(out, miner_pubkey_hash);
            put_u64(out, *unlock_height);
            put_u64(out, *block_height);
        }
    }
}

fn encode_kind(out: &mut Vec<u8>, kind: &TxKind) {
    match kind {
        TxKind::Coinbase { height } => {
            out.push(0);
            put_u64(out, *height);
        }
        TxKind::Transfer => out.push(1),
        TxKind::JobEscrow => out.push(2),
        TxKind::JobClaim {
            output_hash,
            layer_roots,
            payload,
        } => {
            out.push(3);
            put_hash(out, output_hash);
            put_hashes(out, layer_roots);
            put_u32(out, payload.dim);
            put_u32(out, payload.layers);
            put_u32(out, payload.weights_a.len() as u32);
            for &v in &payload.weights_a {
                out.push(v as u8);
            }
            put_u32(out, payload.input_b.len() as u32);
            for &v in &payload.input_b {
                out.push(v as u8);
            }
        }
        TxKind::JobRefund => out.push(4),
        TxKind::Challenge {
            layer,
            actual_output_hash,
        } => {
            out.push(5);
            put_u32(out, *layer);
            put_hash(out, actual_output_hash);
        }
        TxKind::BlockChallenge { block_height } => {
            out.push(6);
            put_u64(out, *block_height);
        }
    }
}

fn encode_output(out: &mut Vec<u8>, output: &TxOutput) {
    put_u64(out, output.amount);
    encode_lock(out, &output.lock);
}

/// Canonical, versioned binary encoding of a transaction (including signatures).
pub fn canonical_tx_bytes(tx: &Transaction) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"PRLT-TX-V1");
    encode_kind(&mut out, &tx.kind);
    put_u32(&mut out, tx.inputs.len() as u32);
    for input in &tx.inputs {
        put_hash(&mut out, &input.prev_out.txid);
        put_u32(&mut out, input.prev_out.vout);
        encode_sig_type(&mut out, input.sig_type);
        put_bytes(&mut out, &input.pubkey);
        put_bytes(&mut out, &input.signature);
    }
    put_u32(&mut out, tx.outputs.len() as u32);
    for output in &tx.outputs {
        encode_output(&mut out, output);
    }
    out
}

/// V2 chain-bound encoding: `PRLT-TX-V2 || chain_id || V1-body-without-prefix`.
/// `chain_id` is the genesis block hash, so testnet/mainnet (and any reset
/// with a new timestamp) get distinct txids even for identical bodies.
/// Reserved for the audit-phase activation; current reset uses distinct
/// genesis hashes + V2 work prefix (see below).
#[allow(dead_code)]
pub fn canonical_tx_bytes_v2(tx: &Transaction, chain_id: &Hash) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"PRLT-TX-V2");
    put_hash(&mut out, chain_id);
    let v1 = canonical_tx_bytes(tx);
    // Strip V1 prefix, keep deterministic body.
    out.extend_from_slice(&v1[b"PRLT-TX-V1".len()..]);
    out
}

/// Canonical signing view: kind, previous outpoints, signature types, the
/// outputs being spent (amount and lock) and the new outputs. Public keys and
/// signatures are excluded (they are attached later).
///
/// Committing to the spent outputs means a signer cannot be tricked about what
/// it spends: if a node lies about an input's amount, the signature does not
/// match the real output and the transaction is invalid, instead of the
/// difference silently becoming fee. `spent[i]` is the output `inputs[i]`
/// spends; a length mismatch makes the digest unusable for any real input.
pub fn canonical_signing_bytes(tx: &Transaction, spent: &[TxOutput]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"PRLT-SIGN-V2");
    encode_kind(&mut out, &tx.kind);
    put_u32(&mut out, tx.inputs.len() as u32);
    for input in &tx.inputs {
        put_hash(&mut out, &input.prev_out.txid);
        put_u32(&mut out, input.prev_out.vout);
        encode_sig_type(&mut out, input.sig_type);
    }
    put_u32(&mut out, spent.len() as u32);
    for prev in spent {
        encode_output(&mut out, prev);
    }
    put_u32(&mut out, tx.outputs.len() as u32);
    for output in &tx.outputs {
        encode_output(&mut out, output);
    }
    out
}

/// Consensus signing view: `PRLT-SIGN-V3 || chain_id || V2-body`. `chain_id`
/// is the network's genesis block hash, so a signature made for one network
/// (testnet, devnet, mainnet, or a chain after a reset) is invalid on every
/// other, even when the same key spends an output with the same outpoint.
pub fn canonical_signing_bytes_v3(
    tx: &Transaction,
    spent: &[TxOutput],
    chain_id: &Hash,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"PRLT-SIGN-V3");
    put_hash(&mut out, chain_id);
    let v2 = canonical_signing_bytes(tx, spent);
    out.extend_from_slice(&v2[b"PRLT-SIGN-V2".len()..]);
    out
}

impl Transaction {
    /// Deterministic transaction ID over the canonical binary encoding.
    /// Legacy V1 (pre-reset); new code uses `txid_with_chain`.
    pub fn txid(&self) -> Hash {
        *blake3::hash(&canonical_tx_bytes(self)).as_bytes()
    }

    /// Chain-bound txid: `BLAKE3(PRLT-TX-V2 || chain_id || body)`.
    pub fn txid_with_chain(&self, chain_id: &Hash) -> Hash {
        *blake3::hash(&canonical_tx_bytes_v2(self, chain_id)).as_bytes()
    }

    /// Signing digest: `BLAKE3(PRLT-SIGN-V3 || chain_id || body)`, where the
    /// body covers `kind`, `inputs[*].prev_out`, `inputs[*].sig_type`, the
    /// spent outputs and `outputs`.
    pub fn signing_digest_with_chain(&self, spent: &[TxOutput], chain_id: &Hash) -> Hash {
        *blake3::hash(&canonical_signing_bytes_v3(self, spent, chain_id)).as_bytes()
    }

    /// Number of bytes in the canonical wire representation.
    pub fn canonical_size(&self) -> usize {
        canonical_tx_bytes(self).len()
    }

    /// Sign all inputs with an ML-DSA-44 key (the Pearlite consensus signature).
    /// `spent[i]` must be the output `inputs[i]` spends, exactly as on chain,
    /// and `chain_id` is the genesis hash of the network it is for.
    pub fn sign_all(&mut self, key: &SigningKey, spent: &[TxOutput], chain_id: &Hash) {
        for input in &mut self.inputs {
            input.sig_type = SigType::MlDsa44;
        }
        let digest = self.signing_digest_with_chain(spent, chain_id);
        let sig = key.sign(&digest);
        let pk = key.public_key();
        for input in &mut self.inputs {
            input.sig_type = SigType::MlDsa44;
            input.pubkey = pk.clone();
            input.signature = sig.clone();
        }
    }

    /// Sign all inputs with the legacy Ed25519 scheme. Kept for test vectors and
    /// pre-genesis tooling only; consensus rejects these at/after the sunset height.
    pub fn sign_all_ed25519(
        &mut self,
        key: &Ed25519SigningKey,
        spent: &[TxOutput],
        chain_id: &Hash,
    ) {
        use ed25519_dalek::Signer as _;
        for input in &mut self.inputs {
            input.sig_type = SigType::Ed25519;
        }
        let digest = self.signing_digest_with_chain(spent, chain_id);
        let sig = key.sign(&digest).to_bytes().to_vec();
        let pk = key.verifying_key().to_bytes().to_vec();
        for input in &mut self.inputs {
            input.sig_type = SigType::Ed25519;
            input.pubkey = pk.clone();
            input.signature = sig.clone();
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct UtxoSet {
    pub entries: HashMap<OutPoint, TxOutput>,
    /// Genesis hash of the chain these outputs belong to. Signatures are
    /// checked against it (`PRLT-SIGN-V3`). `ChainStore` sets it; a set built
    /// with `new()` uses all zeros, which only tests should do.
    pub chain_id: Hash,
}

impl UtxoSet {
    /// The outputs `tx` spends, in input order, as signing needs them.
    pub fn spent_outputs(&self, tx: &Transaction) -> Result<Vec<TxOutput>> {
        tx.inputs
            .iter()
            .map(|input| {
                self.entries
                    .get(&input.prev_out)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing UTXO {:?}", input.prev_out))
            })
            .collect()
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// An empty set for the chain whose genesis hash is `chain_id`.
    pub fn for_chain(chain_id: Hash) -> Self {
        Self {
            entries: HashMap::new(),
            chain_id,
        }
    }

    pub fn balance_of(&self, addr: &Hash) -> u64 {
        self.entries
            .values()
            .filter_map(|out| match &out.lock {
                OutputLock::PubKeyHash(h) | OutputLock::PqcHash(h) if h == addr => Some(out.amount),
                OutputLock::ChallengeLocked {
                    miner_pubkey_hash, ..
                } if miner_pubkey_hash == addr => Some(out.amount),
                OutputLock::BlockReward {
                    miner_pubkey_hash, ..
                } if miner_pubkey_hash == addr => Some(out.amount),
                _ => None,
            })
            .fold(0u64, u64::saturating_add)
    }

    /// Validate and apply a transaction at `block_height`. Returns the fee paid to
    /// the block producer (0 for Coinbase).
    ///
    /// `BlockChallenge` and `Challenge` transactions are rejected here because a
    /// standalone UTXO set cannot prove fraud; the chain layer calls
    /// [`Self::apply_tx_with_fraud`] after re-executing the referenced work.
    pub fn apply_tx(
        &mut self,
        tx: &Transaction,
        block_height: u64,
        max_coinbase: u64,
    ) -> Result<u64> {
        Ok(self
            .apply_tx_with_fraud(tx, block_height, max_coinbase, FraudVerified::none())?
            .fee)
    }

    /// Like [`Self::apply_tx`], but `fraud` carries what the chain layer proved.
    pub fn apply_tx_verified(
        &mut self,
        tx: &Transaction,
        block_height: u64,
        max_coinbase: u64,
        fraud: FraudVerified,
    ) -> Result<u64> {
        Ok(self
            .apply_tx_with_fraud(tx, block_height, max_coinbase, fraud)?
            .fee)
    }

    /// Full validation path used by the chain layer. `fraud` names which fraud
    /// predicate the caller re-executed; the UTXO layer enforces its consequence
    /// (a challenge is only valid when the matching predicate was proved).
    pub fn apply_tx_with_fraud(
        &mut self,
        tx: &Transaction,
        block_height: u64,
        max_coinbase: u64,
        fraud: FraudVerified,
    ) -> Result<ApplyOutcome> {
        let txid = tx.txid();

        // Ed25519 is retired: an output locked to it could never be spent, so
        // creating one would only destroy coins.
        if block_height >= ED25519_SUNSET_HEIGHT {
            ensure!(
                !tx.outputs
                    .iter()
                    .any(|o| matches!(o.lock, OutputLock::PubKeyHash(_))),
                "Ed25519 (PubKeyHash) outputs cannot be created at/after height {ED25519_SUNSET_HEIGHT}"
            );
        }

        if let TxKind::Coinbase { height } = tx.kind {
            ensure!(height == block_height, "coinbase height mismatch");
            ensure!(tx.inputs.is_empty(), "coinbase must have no inputs");
            // Checked sum: release builds wrap on overflow, so an unchecked sum would
            // let outputs like [u64::MAX, reward + 1] wrap to `reward` and mint coins.
            let total_out: u64 = tx
                .outputs
                .iter()
                .try_fold(0u64, |acc, o| acc.checked_add(o.amount))
                .ok_or_else(|| anyhow::anyhow!("coinbase output overflow"))?;
            ensure!(
                total_out <= max_coinbase,
                "coinbase output {total_out} exceeds allowed {max_coinbase}"
            );
            for out in &tx.outputs {
                // A PubKeyHash output can only be spent by an Ed25519 signature,
                // which the sunset rejects at every height above 0, and height 0
                // has no non-coinbase inputs. Minting one therefore destroys the
                // value; refuse it at the only place it could be created.
                ensure!(
                    !matches!(out.lock, OutputLock::PubKeyHash(_)),
                    "coinbase cannot create an Ed25519 PubKeyHash output (unspendable after the sunset)"
                );
                if let OutputLock::BlockReward {
                    block_height: bond_height,
                    unlock_height,
                    ..
                } = &out.lock
                {
                    ensure!(
                        *bond_height == block_height,
                        "block reward bond height must equal its block height"
                    );
                    ensure!(
                        *unlock_height == block_height.saturating_add(CHALLENGE_WINDOW),
                        "block reward unlock height must be exactly CHALLENGE_WINDOW blocks"
                    );
                }
            }
            for (vout, out) in tx.outputs.iter().enumerate() {
                self.entries.insert(
                    OutPoint {
                        txid,
                        vout: vout as u32,
                    },
                    out.clone(),
                );
            }
            return Ok(ApplyOutcome { fee: 0, burned: 0 });
        }

        ensure!(!tx.inputs.is_empty(), "non-coinbase tx must have inputs");
        ensure!(!tx.outputs.is_empty(), "tx must have outputs");
        if let TxKind::JobClaim {
            layer_roots,
            payload,
            ..
        } = &tx.kind
        {
            payload.validate()?;
            ensure!(!layer_roots.is_empty(), "job claim must commit to layers");
            ensure!(
                layer_roots.len() == payload.layers as usize,
                "job claim layer root count must equal payload layers"
            );
            ensure!(
                tx.inputs.len() == 1,
                "job claim must spend exactly one escrow input"
            );
        }
        if matches!(tx.kind, TxKind::Challenge { .. }) {
            ensure!(
                tx.inputs.len() == 2,
                "job challenge requires the claim plus a challenger bond"
            );
            let claim = self
                .entries
                .get(&tx.inputs[0].prev_out)
                .ok_or_else(|| anyhow::anyhow!("challenged claim output is missing"))?;
            ensure!(
                matches!(claim.lock, OutputLock::ChallengeLocked { .. }),
                "challenge input 0 must be a ChallengeLocked claim"
            );
            let bond = self
                .entries
                .get(&tx.inputs[1].prev_out)
                .ok_or_else(|| anyhow::anyhow!("challenger bond output is missing"))?;
            ensure!(
                matches!(
                    bond.lock,
                    OutputLock::PubKeyHash(_) | OutputLock::PqcHash(_)
                ),
                "challenge input 1 must be a spendable bond"
            );
            ensure!(
                bond.amount >= MIN_CHALLENGE_BOND,
                "challenger bond {} below minimum {MIN_CHALLENGE_BOND}",
                bond.amount
            );
        }

        let mut seen_inputs = HashSet::new();
        for input in &tx.inputs {
            ensure!(
                seen_inputs.insert(input.prev_out),
                "duplicate input {:?}",
                input.prev_out
            );
        }

        let spent: Vec<TxOutput> = tx
            .inputs
            .iter()
            .map(|input| {
                self.entries
                    .get(&input.prev_out)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing UTXO {:?}", input.prev_out))
            })
            .collect::<Result<_>>()?;
        let digest = tx.signing_digest_with_chain(&spent, &self.chain_id);
        let mut total_in: u64 = 0;
        let mut burned: u64 = 0;

        for (input, prev) in tx.inputs.iter().zip(spent) {
            match (&tx.kind, &prev.lock) {
                (TxKind::Transfer | TxKind::JobEscrow, OutputLock::PubKeyHash(expected)) => {
                    ensure!(
                        input.sig_type == SigType::Ed25519,
                        "P2PKH requires an Ed25519 input"
                    );
                    ensure!(
                        pubkey_hash(&input.pubkey) == *expected,
                        "pubkey hash mismatch"
                    );
                    verify_sig(input, &digest, block_height)?;
                }
                (TxKind::Transfer | TxKind::JobEscrow, OutputLock::PqcHash(expected)) => {
                    ensure!(
                        input.sig_type == SigType::MlDsa44,
                        "PQC lock requires an ML-DSA-44 input"
                    );
                    ensure!(
                        pubkey_hash(&input.pubkey) == *expected,
                        "pubkey hash mismatch"
                    );
                    verify_sig(input, &digest, block_height)?;
                }
                (
                    TxKind::Transfer | TxKind::JobEscrow,
                    OutputLock::ChallengeLocked {
                        miner_pubkey_hash,
                        unlock_height,
                        ..
                    },
                ) => {
                    ensure!(
                        block_height >= *unlock_height,
                        "challenge-locked UTXO not yet unlocked"
                    );
                    ensure!(
                        pubkey_hash(&input.pubkey) == *miner_pubkey_hash,
                        "miner pubkey hash mismatch"
                    );
                    verify_sig(input, &digest, block_height)?;
                }
                (
                    TxKind::JobClaim {
                        output_hash,
                        payload,
                        ..
                    },
                    OutputLock::JobEscrow {
                        expiry_height,
                        model_hash: escrow_model,
                        input_hash: escrow_input,
                        ..
                    },
                ) => {
                    ensure!(
                        block_height <= *expiry_height,
                        "job escrow expired at height {expiry_height}"
                    );
                    // The claim must execute the job the escrow pays for. Without
                    // this an escrow can be claimed with a trivial self-consistent
                    // job (dim 1, one layer) and paid for work never done.
                    ensure!(
                        payload.model_hash() == *escrow_model
                            && payload.input_hash() == *escrow_input,
                        "job claim payload does not match the escrow's job"
                    );
                    // Miner claims the job into a ChallengeLocked output that names
                    // the escrow txid and the committed final output.
                    ensure!(
                        tx.outputs.iter().all(|o| matches!(
                            o.lock,
                            OutputLock::ChallengeLocked {
                                miner_pubkey_hash,
                                unlock_height,
                                job_txid,
                                claimed_output_hash,
                            } if claimed_output_hash == *output_hash
                                && job_txid == input.prev_out.txid
                                && unlock_height == block_height.saturating_add(CHALLENGE_WINDOW)
                                && miner_pubkey_hash == pubkey_hash(&input.pubkey)
                        )),
                        "JobClaim outputs must be ChallengeLocked for exactly CHALLENGE_WINDOW blocks"
                    );
                    verify_sig(input, &digest, block_height)?;
                }
                (
                    TxKind::JobRefund,
                    OutputLock::JobEscrow {
                        expiry_height,
                        buyer_pubkey_hash,
                        ..
                    },
                ) => {
                    ensure!(
                        block_height > *expiry_height,
                        "job escrow has not expired yet"
                    );
                    ensure!(
                        pubkey_hash(&input.pubkey) == *buyer_pubkey_hash,
                        "only buyer can refund expired job"
                    );
                    verify_sig(input, &digest, block_height)?;
                }
                (
                    TxKind::Transfer | TxKind::JobEscrow,
                    OutputLock::BlockReward {
                        miner_pubkey_hash,
                        unlock_height,
                        ..
                    },
                ) => {
                    ensure!(
                        block_height >= *unlock_height,
                        "block reward still bonded for challenge window"
                    );
                    ensure!(
                        pubkey_hash(&input.pubkey) == *miner_pubkey_hash,
                        "miner pubkey hash mismatch"
                    );
                    verify_sig(input, &digest, block_height)?;
                }
                (
                    TxKind::BlockChallenge {
                        block_height: challenged,
                    },
                    OutputLock::BlockReward {
                        unlock_height,
                        block_height: reward_height,
                        ..
                    },
                ) => {
                    ensure!(
                        fraud.block_verified(),
                        "block challenge requires a verified full-computation mismatch"
                    );
                    ensure!(
                        block_height < *unlock_height,
                        "block challenge window already closed"
                    );
                    ensure!(
                        challenged == reward_height,
                        "challenge height does not match bonded block"
                    );
                    verify_sig(input, &digest, block_height)?;
                }
                (
                    TxKind::Challenge { .. },
                    OutputLock::ChallengeLocked {
                        unlock_height,
                        claimed_output_hash,
                        ..
                    },
                ) => {
                    ensure!(
                        fraud.job_verified(),
                        "job challenge requires a verified re-execution mismatch"
                    );
                    ensure!(
                        block_height < *unlock_height,
                        "challenge window already closed"
                    );
                    let TxKind::Challenge {
                        actual_output_hash, ..
                    } = &tx.kind
                    else {
                        unreachable!()
                    };
                    ensure!(
                        actual_output_hash != claimed_output_hash,
                        "cannot challenge valid output"
                    );
                    verify_sig(input, &digest, block_height)?;
                }
                (TxKind::Challenge { .. }, OutputLock::PubKeyHash(expected))
                | (TxKind::Challenge { .. }, OutputLock::PqcHash(expected)) => {
                    ensure!(
                        prev.amount >= MIN_CHALLENGE_BOND,
                        "challenger bond {} below minimum {MIN_CHALLENGE_BOND}",
                        prev.amount
                    );
                    ensure!(
                        pubkey_hash(&input.pubkey) == *expected,
                        "challenger pubkey hash mismatch"
                    );
                    verify_sig(input, &digest, block_height)?;
                }
                _ => bail!("invalid input lock type for tx kind {:?}", tx.kind),
            }

            if matches!(tx.kind, TxKind::JobClaim { .. })
                && matches!(prev.lock, OutputLock::JobEscrow { .. })
            {
                // The burn is charged when a job is claimed, not when it is
                // refunded after expiry: a refund returns the buyer's own
                // escrow untouched because no work was bought, while a claim
                // sells finished compute and pays the protocol fee on it. This
                // is deliberate and bounded (one burn per escrow, since a
                // claimed escrow leaves the set); `refund-job` documents the
                // same rule.
                burned = prev
                    .amount
                    .checked_mul(JOB_FEE_BURN_BPS)
                    .ok_or_else(|| anyhow::anyhow!("claim burn overflows"))?
                    / 10_000;
            }

            total_in = total_in
                .checked_add(prev.amount)
                .ok_or_else(|| anyhow::anyhow!("input overflow"))?;
        }

        let total_out: u64 = tx
            .outputs
            .iter()
            .try_fold(0u64, |acc, o| acc.checked_add(o.amount))
            .ok_or_else(|| anyhow::anyhow!("output overflow"))?;

        ensure!(
            total_in >= total_out.saturating_add(burned),
            "insufficient input amount (burn {burned})"
        );

        for input in &tx.inputs {
            self.entries.remove(&input.prev_out);
        }
        for (vout, out) in tx.outputs.iter().enumerate() {
            self.entries.insert(
                OutPoint {
                    txid,
                    vout: vout as u32,
                },
                out.clone(),
            );
        }

        Ok(ApplyOutcome {
            fee: total_in - total_out - burned,
            burned,
        })
    }
}

fn verify_sig(input: &TxInput, digest: &Hash, block_height: u64) -> Result<()> {
    match input.sig_type {
        SigType::Ed25519 => {
            ensure!(
                block_height < ED25519_SUNSET_HEIGHT,
                "Ed25519 spends are disabled at/after height {ED25519_SUNSET_HEIGHT}"
            );
            let pubkey: [u8; 32] = input
                .pubkey
                .as_slice()
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid Ed25519 public key length"))?;
            let vk = VerifyingKey::from_bytes(&pubkey)?;
            let sig_arr: [u8; 64] = input
                .signature
                .as_slice()
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid Ed25519 signature length"))?;
            let sig = Ed25519Signature::from_bytes(&sig_arr);
            vk.verify(digest, &sig)?;
        }
        SigType::MlDsa44 => verify_ml_dsa_44(&input.pubkey, digest, &input.signature)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chain id of `UtxoSet::new()`.
    const TEST_CHAIN: Hash = [0u8; 32];

    fn job_payload(layers: u32) -> ComputeJobPayload {
        ComputeJobPayload {
            dim: 1,
            layers,
            weights_a: vec![1],
            input_b: vec![1],
        }
    }

    fn coinbase(height: u64, amount: u64, addr: Hash) -> Transaction {
        Transaction {
            kind: TxKind::Coinbase { height },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount,
                lock: OutputLock::PqcHash(addr),
            }],
        }
    }

    #[test]
    fn test_transfer_and_job_escrow_claim_lifecycle() {
        let mut utxos = UtxoSet::new();
        let buyer = SigningKey::generate();
        let miner = SigningKey::generate();
        let buyer_addr = buyer.address();
        let miner_addr = miner.address();

        let cb = coinbase(1, 1_000_000, buyer_addr);
        utxos.apply_tx(&cb, 1, 1_000_000).unwrap();
        assert_eq!(utxos.balance_of(&buyer_addr), 1_000_000);

        // The escrow names the job the claim will execute, so the hashes come
        // from the payload rather than being arbitrary.
        let payload = job_payload(2);
        let mut escrow_tx = Transaction {
            kind: TxKind::JobEscrow,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: cb.txid(),
                    vout: 0,
                },
                sig_type: SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![
                TxOutput {
                    amount: 100_000,
                    lock: OutputLock::JobEscrow {
                        model_hash: payload.model_hash(),
                        input_hash: payload.input_hash(),
                        work_units: 10_000,
                        expiry_height: 20,
                        buyer_pubkey_hash: buyer_addr,
                        min_vram_mb: DEFAULT_MIN_VRAM_MB,
                    },
                },
                TxOutput {
                    amount: 899_000,
                    lock: OutputLock::PqcHash(buyer_addr),
                },
            ],
        };
        escrow_tx.sign_all(
            &buyer,
            &utxos.spent_outputs(&escrow_tx).unwrap(),
            &TEST_CHAIN,
        );
        let fee = utxos.apply_tx(&escrow_tx, 2, 1_000_000).unwrap();
        assert_eq!(fee, 1_000);

        let out_hash = [9; 32];
        let mut claim_tx = Transaction {
            kind: TxKind::JobClaim {
                output_hash: out_hash,
                layer_roots: vec![[3; 32], out_hash],
                payload,
            },
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: escrow_tx.txid(),
                    vout: 0,
                },
                sig_type: SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 95_000,
                lock: OutputLock::ChallengeLocked {
                    miner_pubkey_hash: miner_addr,
                    unlock_height: 3 + CHALLENGE_WINDOW,
                    job_txid: escrow_tx.txid(),
                    claimed_output_hash: out_hash,
                },
            }],
        };
        claim_tx.sign_all(
            &miner,
            &utxos.spent_outputs(&claim_tx).unwrap(),
            &TEST_CHAIN,
        );
        let outcome = utxos
            .apply_tx_with_fraud(&claim_tx, 3, 0, FraudVerified::none())
            .unwrap();
        assert_eq!(outcome.burned, 5_000);
        assert_eq!(outcome.fee, 0);
        assert_eq!(utxos.balance_of(&miner_addr), 95_000);
    }

    #[test]
    fn test_job_claim_burn_is_enforced() {
        let mut utxos = UtxoSet::new();
        let buyer = SigningKey::generate();
        let miner = SigningKey::generate();
        let buyer_addr = buyer.address();
        let miner_addr = miner.address();
        let payload = job_payload(1);
        let escrow = Transaction {
            kind: TxKind::Coinbase { height: 1 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 10_000,
                lock: OutputLock::JobEscrow {
                    model_hash: payload.model_hash(),
                    input_hash: payload.input_hash(),
                    work_units: 1,
                    expiry_height: 10,
                    buyer_pubkey_hash: buyer_addr,
                    min_vram_mb: DEFAULT_MIN_VRAM_MB,
                },
            }],
        };
        utxos.apply_tx(&escrow, 1, 10_000).unwrap();

        let escrow_out = utxos
            .spent_outputs(&Transaction {
                kind: TxKind::Transfer,
                inputs: vec![TxInput {
                    prev_out: OutPoint {
                        txid: escrow.txid(),
                        vout: 0,
                    },
                    sig_type: SigType::MlDsa44,
                    pubkey: vec![],
                    signature: vec![],
                }],
                outputs: vec![],
            })
            .unwrap();
        let make_claim = |amount: u64| {
            let mut tx = Transaction {
                kind: TxKind::JobClaim {
                    output_hash: [7; 32],
                    layer_roots: vec![[7; 32]],
                    payload: payload.clone(),
                },
                inputs: vec![TxInput {
                    prev_out: OutPoint {
                        txid: escrow.txid(),
                        vout: 0,
                    },
                    sig_type: SigType::MlDsa44,
                    pubkey: vec![],
                    signature: vec![],
                }],
                outputs: vec![TxOutput {
                    amount,
                    lock: OutputLock::ChallengeLocked {
                        miner_pubkey_hash: miner_addr,
                        unlock_height: 2 + CHALLENGE_WINDOW,
                        job_txid: escrow.txid(),
                        claimed_output_hash: [7; 32],
                    },
                }],
            };
            tx.sign_all(&miner, &escrow_out, &TEST_CHAIN);
            tx
        };

        let too_much = make_claim(9_600);
        assert!(utxos.apply_tx(&too_much, 2, 0).is_err());

        // A claim cannot shorten its own challenge window.
        let mut early = make_claim(9_500);
        if let Some(output) = early.outputs.first_mut() {
            if let OutputLock::ChallengeLocked { unlock_height, .. } = &mut output.lock {
                *unlock_height = 2;
            }
        }
        early.sign_all(&miner, &utxos.spent_outputs(&early).unwrap(), &TEST_CHAIN);
        let err = utxos.apply_tx(&early, 2, 0).unwrap_err().to_string();
        assert!(err.contains("CHALLENGE_WINDOW"), "unexpected error: {err}");

        utxos.apply_tx(&make_claim(9_500), 2, 0).unwrap();
    }

    /// A node that lies to a wallet about an input's amount cannot turn the
    /// difference into fee: the signature covers the real spent output.
    #[test]
    fn test_signature_rejects_a_misreported_input_amount() {
        let mut utxos = UtxoSet::new();
        let key = SigningKey::generate();
        let cb = coinbase(1, 1_000_000, key.address());
        utxos.apply_tx(&cb, 1, 1_000_000).unwrap();
        let mut tx = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: cb.txid(),
                    vout: 0,
                },
                sig_type: SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 1_000,
                lock: OutputLock::PqcHash([5; 32]),
            }],
        };
        // The wallet was told the output holds 1,010 nacre and planned a 10 fee.
        let lie = vec![TxOutput {
            amount: 1_010,
            lock: OutputLock::PqcHash(key.address()),
        }];
        tx.sign_all(&key, &lie, &TEST_CHAIN);
        assert!(utxos.clone().apply_tx(&tx, 2, 0).is_err());
        // Signed over the real output, the same transaction is valid.
        tx.sign_all(&key, &utxos.spent_outputs(&tx).unwrap(), &TEST_CHAIN);
        assert_eq!(utxos.apply_tx(&tx, 2, 0).unwrap(), 999_000);
    }

    #[test]
    fn test_block_reward_bond_prevents_early_spend() {
        let mut utxos = UtxoSet::new();
        let miner = SigningKey::generate();
        let miner_addr = miner.address();
        let sink = SigningKey::generate().address();

        let cb = Transaction {
            kind: TxKind::Coinbase { height: 3 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 1000,
                lock: OutputLock::BlockReward {
                    miner_pubkey_hash: miner_addr,
                    unlock_height: 3 + CHALLENGE_WINDOW,
                    block_height: 3,
                },
            }],
        };
        utxos.apply_tx(&cb, 3, 1000).unwrap();
        assert_eq!(utxos.balance_of(&miner_addr), 1000);

        let mut spend = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: cb.txid(),
                    vout: 0,
                },
                sig_type: SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 1000,
                lock: OutputLock::PqcHash(sink),
            }],
        };
        spend.sign_all(&miner, &utxos.spent_outputs(&spend).unwrap(), &TEST_CHAIN);
        assert!(
            utxos.apply_tx(&spend, 3 + CHALLENGE_WINDOW - 1, 0).is_err(),
            "bonded reward must not be spendable inside the challenge window"
        );
        utxos.apply_tx(&spend, 3 + CHALLENGE_WINDOW, 0).unwrap();
        assert_eq!(utxos.balance_of(&sink), 1000);
    }

    #[test]
    fn test_block_reward_bond_height_is_enforced() {
        let mut utxos = UtxoSet::new();
        let miner_addr = [7u8; 32];
        let bad = Transaction {
            kind: TxKind::Coinbase { height: 5 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 1000,
                lock: OutputLock::BlockReward {
                    miner_pubkey_hash: miner_addr,
                    unlock_height: 5 + CHALLENGE_WINDOW,
                    block_height: 4, // lies about which block this reward belongs to
                },
            }],
        };
        let err = utxos.apply_tx(&bad, 5, 1000).unwrap_err().to_string();
        assert!(err.contains("bond height"), "unexpected error: {err}");

        // Even the right block height cannot shorten the bond window.
        let early = Transaction {
            kind: TxKind::Coinbase { height: 5 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 1000,
                lock: OutputLock::BlockReward {
                    miner_pubkey_hash: miner_addr,
                    unlock_height: 5,
                    block_height: 5,
                },
            }],
        };
        let err = utxos.apply_tx(&early, 5, 1000).unwrap_err().to_string();
        assert!(
            err.contains("exactly CHALLENGE_WINDOW"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_block_challenge_requires_verified_fraud() {
        let mut utxos = UtxoSet::new();
        let miner_addr = [1u8; 32];
        let challenger = SigningKey::generate();
        let challenger_addr = challenger.address();

        let cb = Transaction {
            kind: TxKind::Coinbase { height: 2 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 500,
                lock: OutputLock::BlockReward {
                    miner_pubkey_hash: miner_addr,
                    unlock_height: 2 + CHALLENGE_WINDOW,
                    block_height: 2,
                },
            }],
        };
        utxos.apply_tx(&cb, 2, 500).unwrap();

        let mut challenge = Transaction {
            kind: TxKind::BlockChallenge { block_height: 2 },
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: cb.txid(),
                    vout: 0,
                },
                sig_type: SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 500,
                lock: OutputLock::PqcHash(challenger_addr),
            }],
        };
        challenge.sign_all(
            &challenger,
            &utxos.spent_outputs(&challenge).unwrap(),
            &TEST_CHAIN,
        );

        // Standalone UTXO sets cannot prove fraud, so the flag must be false -> reject.
        let err = utxos.apply_tx(&challenge, 3, 0).unwrap_err().to_string();
        assert!(err.contains("verified"), "unexpected error: {err}");

        // With the chain layer confirming the fraud, the slash succeeds.
        utxos
            .apply_tx_verified(&challenge, 3, 0, FraudVerified::block())
            .unwrap();
        assert_eq!(utxos.balance_of(&challenger_addr), 500);
        assert_eq!(utxos.balance_of(&miner_addr), 0);

        // The window must still be open.
        let mut utxos2 = UtxoSet::new();
        utxos2.apply_tx(&cb, 2, 500).unwrap();
        let err = utxos2
            .apply_tx_verified(&challenge, 2 + CHALLENGE_WINDOW, 0, FraudVerified::block())
            .unwrap_err()
            .to_string();
        assert!(err.contains("window"), "unexpected error: {err}");
    }

    #[test]
    fn test_challenge_slashes_fraudulent_claim_and_requires_bond() {
        let mut utxos = UtxoSet::new();
        let miner = SigningKey::generate();
        let verifier = SigningKey::generate();
        let miner_addr = miner.address();
        let verifier_addr = verifier.address();

        let claim_tx = Transaction {
            kind: TxKind::Coinbase { height: 1 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 500,
                lock: OutputLock::ChallengeLocked {
                    miner_pubkey_hash: miner_addr,
                    unlock_height: 15,
                    job_txid: [4u8; 32],
                    claimed_output_hash: [0x11; 32],
                },
            }],
        };
        utxos.apply_tx(&claim_tx, 1, 500).unwrap();

        // Bond UTXO owned by the challenger.
        let bond_cb = coinbase(2, MIN_CHALLENGE_BOND, verifier_addr);
        utxos.apply_tx(&bond_cb, 2, MIN_CHALLENGE_BOND).unwrap();

        let mut challenge = Transaction {
            kind: TxKind::Challenge {
                layer: 0,
                actual_output_hash: [0x22; 32],
            },
            inputs: vec![
                TxInput {
                    prev_out: OutPoint {
                        txid: claim_tx.txid(),
                        vout: 0,
                    },
                    sig_type: SigType::MlDsa44,
                    pubkey: vec![],
                    signature: vec![],
                },
                TxInput {
                    prev_out: OutPoint {
                        txid: bond_cb.txid(),
                        vout: 0,
                    },
                    sig_type: SigType::MlDsa44,
                    pubkey: vec![],
                    signature: vec![],
                },
            ],
            outputs: vec![TxOutput {
                amount: 500 + MIN_CHALLENGE_BOND,
                lock: OutputLock::PqcHash(verifier_addr),
            }],
        };
        challenge.sign_all(
            &verifier,
            &utxos.spent_outputs(&challenge).unwrap(),
            &TEST_CHAIN,
        );

        let err = utxos.apply_tx(&challenge, 5, 0).unwrap_err().to_string();
        assert!(err.contains("verified"), "unexpected error: {err}");

        let mut two_claim_utxos = utxos.clone();
        utxos
            .apply_tx_with_fraud(&challenge, 5, 0, FraudVerified::job())
            .unwrap();
        assert_eq!(utxos.balance_of(&miner_addr), 0);
        assert_eq!(utxos.balance_of(&verifier_addr), 500 + MIN_CHALLENGE_BOND);

        // A challenge without the bond input is rejected.
        let mut unbonded = challenge.clone();
        unbonded.inputs.pop();
        unbonded.outputs[0].amount = 500;
        unbonded.sign_all(
            &verifier,
            &two_claim_utxos.spent_outputs(&unbonded).unwrap(),
            &TEST_CHAIN,
        );
        let err = utxos
            .apply_tx_with_fraud(&unbonded, 6, 0, FraudVerified::job())
            .unwrap_err()
            .to_string();
        assert!(err.contains("bond"), "unexpected error: {err}");

        // A second ChallengeLocked claim cannot masquerade as the bond.
        let mut two_claims = challenge.clone();
        two_claims.inputs[1].prev_out = OutPoint {
            txid: claim_tx.txid(),
            vout: 0,
        };
        two_claims.sign_all(
            &verifier,
            &two_claim_utxos.spent_outputs(&two_claims).unwrap(),
            &TEST_CHAIN,
        );
        let err = two_claim_utxos
            .apply_tx_with_fraud(&two_claims, 5, 0, FraudVerified::job())
            .unwrap_err()
            .to_string();
        assert!(err.contains("spendable bond"), "unexpected error: {err}");
    }

    #[test]
    fn test_job_refund_after_expiry() {
        let mut utxos = UtxoSet::new();
        let buyer = SigningKey::generate();
        let buyer_addr = buyer.address();

        let escrow = Transaction {
            kind: TxKind::Coinbase { height: 1 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 250,
                lock: OutputLock::JobEscrow {
                    model_hash: [1; 32],
                    input_hash: [2; 32],
                    work_units: 1000,
                    expiry_height: 10,
                    buyer_pubkey_hash: buyer_addr,
                    min_vram_mb: DEFAULT_MIN_VRAM_MB,
                },
            }],
        };
        utxos.apply_tx(&escrow, 1, 250).unwrap();

        let mut refund = Transaction {
            kind: TxKind::JobRefund,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: escrow.txid(),
                    vout: 0,
                },
                sig_type: SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 250,
                lock: OutputLock::PqcHash(buyer_addr),
            }],
        };
        refund.sign_all(&buyer, &utxos.spent_outputs(&refund).unwrap(), &TEST_CHAIN);
        // Before expiry must fail
        assert!(utxos.apply_tx(&refund, 10, 0).is_err());

        // A miner cannot claim an expired escrow; the buyer gets it back.
        let miner = SigningKey::generate();
        let mut late_claim = Transaction {
            kind: TxKind::JobClaim {
                output_hash: [9; 32],
                layer_roots: vec![[9; 32]],
                payload: job_payload(1),
            },
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: escrow.txid(),
                    vout: 0,
                },
                sig_type: SigType::MlDsa44,
                pubkey: Vec::new(),
                signature: Vec::new(),
            }],
            outputs: vec![TxOutput {
                amount: 237,
                lock: OutputLock::ChallengeLocked {
                    miner_pubkey_hash: miner.address(),
                    unlock_height: 11 + CHALLENGE_WINDOW,
                    job_txid: escrow.txid(),
                    claimed_output_hash: [9; 32],
                },
            }],
        };
        late_claim.sign_all(
            &miner,
            &utxos.spent_outputs(&late_claim).unwrap(),
            &TEST_CHAIN,
        );
        let err = utxos.apply_tx(&late_claim, 11, 0).unwrap_err().to_string();
        assert!(err.contains("expired"), "unexpected error: {err}");

        // After expiry succeeds
        utxos.apply_tx(&refund, 11, 0).unwrap();
        assert_eq!(utxos.balance_of(&buyer_addr), 250);
    }

    #[test]
    fn test_duplicate_inputs_are_rejected() {
        let mut utxos = UtxoSet::new();
        let key = SigningKey::generate();
        let addr = key.address();
        let cb = coinbase(1, 1000, addr);
        utxos.apply_tx(&cb, 1, 1000).unwrap();

        let mut double_spend = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![
                TxInput {
                    prev_out: OutPoint {
                        txid: cb.txid(),
                        vout: 0,
                    },
                    sig_type: SigType::MlDsa44,
                    pubkey: Vec::new(),
                    signature: Vec::new(),
                },
                TxInput {
                    prev_out: OutPoint {
                        txid: cb.txid(),
                        vout: 0,
                    },
                    sig_type: SigType::MlDsa44,
                    pubkey: Vec::new(),
                    signature: Vec::new(),
                },
            ],
            outputs: vec![TxOutput {
                amount: 2000,
                lock: OutputLock::PqcHash(addr),
            }],
        };
        double_spend.sign_all(
            &key,
            &utxos.spent_outputs(&double_spend).unwrap(),
            &TEST_CHAIN,
        );
        let err = utxos.apply_tx(&double_spend, 2, 0).unwrap_err().to_string();
        assert!(err.contains("duplicate input"), "unexpected error: {err}");
    }

    #[test]
    fn test_coinbase_output_overflow_is_rejected() {
        // [u64::MAX, reward + 1] wraps to `reward` with an unchecked sum.
        let reward = 1000u64;
        let addr = [9u8; 32];
        let mut cb = coinbase(1, u64::MAX, addr);
        cb.outputs.push(TxOutput {
            amount: reward + 1,
            lock: OutputLock::PqcHash(addr),
        });
        let mut utxos = UtxoSet::new();
        let err = utxos.apply_tx(&cb, 1, reward).unwrap_err().to_string();
        assert!(err.contains("overflow"), "unexpected error: {err}");
        assert!(utxos.entries.is_empty(), "no output may be created");
    }

    #[test]
    fn test_pqc_spend_and_legacy_ed25519_rejection() {
        let mut utxos = UtxoSet::new();
        let key = SigningKey::generate();
        let addr = key.address();
        let cb = coinbase(1, 1000, addr);
        utxos.apply_tx(&cb, 1, 1000).unwrap();

        let mut spend = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: cb.txid(),
                    vout: 0,
                },
                sig_type: SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 1000,
                lock: OutputLock::PqcHash(addr),
            }],
        };
        spend.sign_all(&key, &utxos.spent_outputs(&spend).unwrap(), &TEST_CHAIN);
        utxos.apply_tx(&spend, 2, 0).unwrap();

        // Corrupt the ML-DSA signature on a fresh UTXO.
        let cb2 = coinbase(3, 1000, addr);
        utxos.apply_tx(&cb2, 3, 1000).unwrap();
        let mut bad = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: cb2.txid(),
                    vout: 0,
                },
                sig_type: SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 1000,
                lock: OutputLock::PqcHash(addr),
            }],
        };
        bad.sign_all(&key, &utxos.spent_outputs(&bad).unwrap(), &TEST_CHAIN);
        if let Some(input) = bad.inputs.first_mut() {
            input.signature[0] ^= 1;
        }
        let err = utxos.apply_tx(&bad, 4, 0).unwrap_err().to_string();
        assert!(err.contains("ML-DSA"), "unexpected error: {err}");

        // Legacy Ed25519 outputs are refused from the sunset height (1) onward.
        let legacy = Ed25519SigningKey::generate(&mut rand::rngs::OsRng);
        let legacy_cb = Transaction {
            kind: TxKind::Coinbase { height: 2 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 1000,
                lock: OutputLock::PubKeyHash(pubkey_hash(&legacy.verifying_key().to_bytes())),
            }],
        };
        // Such outputs can no longer be created (see
        // `test_new_ed25519_outputs_are_rejected`); insert one as if it
        // existed from before the sunset.
        assert!(utxos.clone().apply_tx(&legacy_cb, 2, 1000).is_err());
        utxos.entries.insert(
            OutPoint {
                txid: legacy_cb.txid(),
                vout: 0,
            },
            legacy_cb.outputs[0].clone(),
        );
        let mut legacy_spend = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: legacy_cb.txid(),
                    vout: 0,
                },
                sig_type: SigType::Ed25519,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 1000,
                lock: OutputLock::PqcHash(addr),
            }],
        };
        legacy_spend.sign_all_ed25519(
            &legacy,
            &utxos.spent_outputs(&legacy_spend).unwrap(),
            &TEST_CHAIN,
        );
        let err = utxos.apply_tx(&legacy_spend, 3, 0).unwrap_err().to_string();
        assert!(err.contains("Ed25519"), "unexpected error: {err}");
    }

    #[test]
    fn test_canonical_txid_and_signing_digest_are_stable() {
        let key = SigningKey::generate();
        let mut tx = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: OutPoint {
                    txid: [1; 32],
                    vout: 3,
                },
                sig_type: SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: 42,
                lock: OutputLock::PqcHash(key.address()),
            }],
        };
        let before_sign = tx.txid();
        let spent = vec![TxOutput {
            amount: 50,
            lock: OutputLock::PqcHash(key.address()),
        }];
        let digest = tx.signing_digest_with_chain(&spent, &TEST_CHAIN);
        tx.sign_all(&key, &spent, &TEST_CHAIN);
        assert_ne!(before_sign, tx.txid());
        assert_eq!(digest, tx.signing_digest_with_chain(&spent, &TEST_CHAIN));
        // The digest commits to what is spent: a different amount or lock changes it.
        let mut more = spent.clone();
        more[0].amount = 51;
        assert_ne!(digest, tx.signing_digest_with_chain(&more, &TEST_CHAIN));
        let mut other_lock = spent.clone();
        other_lock[0].lock = OutputLock::PqcHash([0; 32]);
        assert_ne!(
            digest,
            tx.signing_digest_with_chain(&other_lock, &TEST_CHAIN)
        );
        // ...and to the chain.
        assert_ne!(digest, tx.signing_digest_with_chain(&spent, &[1u8; 32]));
        assert_eq!(tx.txid(), tx.txid());

        // Changing the mode/enum tag must change the txid.
        let mut other = tx.clone();
        other.kind = TxKind::JobRefund;
        assert_ne!(tx.txid(), other.txid());
    }

    fn pqc_spend(key: &SigningKey, prev: OutPoint, spent: &TxOutput, chain: &Hash) -> Transaction {
        let mut tx = Transaction {
            kind: TxKind::Transfer,
            inputs: vec![TxInput {
                prev_out: prev,
                sig_type: SigType::MlDsa44,
                pubkey: vec![],
                signature: vec![],
            }],
            outputs: vec![TxOutput {
                amount: spent.amount - 10_000,
                lock: OutputLock::PqcHash([5u8; 32]),
            }],
        };
        tx.sign_all(key, std::slice::from_ref(spent), chain);
        tx
    }

    #[test]
    fn test_signature_is_bound_to_its_chain() {
        let key = SigningKey::generate();
        let (testnet, mainnet) = ([0x7eu8; 32], [0x3au8; 32]);
        let prev = OutPoint {
            txid: [9u8; 32],
            vout: 0,
        };
        let out = TxOutput {
            amount: 1_000_000,
            lock: OutputLock::PqcHash(key.address()),
        };
        // The same key and the same outpoint exist on both chains, as with a
        // coinbase of equal height and amount mined by a reused key.
        let mut on_testnet = UtxoSet::for_chain(testnet);
        let mut on_mainnet = UtxoSet::for_chain(mainnet);
        on_testnet.entries.insert(prev, out.clone());
        on_mainnet.entries.insert(prev, out.clone());

        let tx = pqc_spend(&key, prev, &out, &testnet);
        let err = on_mainnet.clone().apply_tx(&tx, 10, 0).unwrap_err();
        assert!(
            err.to_string().contains("invalid ML-DSA-44 signature"),
            "{err}"
        );
        assert!(on_testnet.apply_tx(&tx, 10, 0).is_ok());
        let for_mainnet = pqc_spend(&key, prev, &out, &mainnet);
        assert!(on_mainnet.apply_tx(&for_mainnet, 10, 0).is_ok());
    }

    #[test]
    fn test_new_ed25519_outputs_are_rejected() {
        let key = SigningKey::generate();
        let prev = OutPoint {
            txid: [9u8; 32],
            vout: 0,
        };
        let out = TxOutput {
            amount: 1_000_000,
            lock: OutputLock::PqcHash(key.address()),
        };
        let mut utxos = UtxoSet::new();
        utxos.entries.insert(prev, out.clone());
        let mut tx = pqc_spend(&key, prev, &out, &TEST_CHAIN);
        tx.outputs[0].lock = OutputLock::PubKeyHash([5u8; 32]);
        tx.sign_all(&key, std::slice::from_ref(&out), &TEST_CHAIN);
        let err = utxos
            .clone()
            .apply_tx(&tx, ED25519_SUNSET_HEIGHT, 0)
            .unwrap_err();
        assert!(err.to_string().contains("PubKeyHash"), "{err}");
        // A coinbase cannot create one either.
        let coinbase = Transaction {
            kind: TxKind::Coinbase { height: 5 },
            inputs: vec![],
            outputs: vec![TxOutput {
                amount: 1,
                lock: OutputLock::PubKeyHash([5u8; 32]),
            }],
        };
        assert!(utxos.apply_tx(&coinbase, 5, 10).is_err());
    }
}
