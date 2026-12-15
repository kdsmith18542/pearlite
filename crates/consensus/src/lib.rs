pub mod forge;

use anyhow::{ensure, Result};
use primitive_types::{U256, U512};
use serde::{Deserialize, Serialize};
use utxo::{canonical_tx_bytes, Hash, Transaction};

pub use utxo::ComputeJobPayload;

pub use utxo::CHALLENGE_WINDOW;

pub const SPOT_CHECK_COUNT: usize = 8;

/// Decimal places in one PRLT. Amounts are stored as integer minor units ("nacre").
pub const DECIMALS: u32 = 6;
/// Base units ("nacre") per whole PRLT (`10^DECIMALS`). 1 PRLT = 1,000,000 nacre.
pub const BASE_UNITS_PER_PRLT: u64 = 1_000_000;
/// Initial block reward after the launch ramp: ~347 PRLT in nacre.
pub const INITIAL_BLOCK_REWARD: u64 = 347 * BASE_UNITS_PER_PRLT;
/// Permanent tail emission: 10 PRLT per block.
pub const TAIL_BLOCK_REWARD: u64 = 10 * BASE_UNITS_PER_PRLT;
/// Reward halves every 2,000,000 blocks (same shape as the original schedule).
pub const HALVING_INTERVAL_BLOCKS: u64 = 2_000_000;
/// Linear launch ramp: 0 -> full reward over the first 30,000 blocks.
pub const LAUNCH_RAMP_BLOCKS: u64 = 30_000;

/// Fixed-point scale for the per-block decay factor.
const DECAY_SCALE: u128 = 1 << 32;
/// `round(2^(-1/2,000,000) * 2^32)`, computed offline (no floating point in consensus).
const DECAY_PER_BLOCK: u128 = 4_294_965_807;

/// Consensus block-size ceiling (canonical encoding, bytes).
pub const MAX_BLOCK_BYTES: usize = 2_000_000;
/// Maximum job-related transactions per block.
pub const MAX_JOB_TXS_PER_BLOCK: usize = 100;
/// Hard ceiling on all transactions in a block (size is the real limiter).
pub const MAX_TXS_PER_BLOCK: usize = 10_000;
/// Node policy: minimum relay fee in nacre per canonical byte.
pub const MIN_RELAY_FEE_PER_BYTE: u64 = 1;
/// How far ahead of the local clock a header timestamp may be. It must stay close
/// to the block time: a large allowance lets a miner stamp blocks far ahead so
/// the retarget sees maximum solve times and eases the target.
pub const MAX_FUTURE_DRIFT_SECS: u64 = 2 * 60;
/// Median-time-past window (11 headers, Bitcoin-style).
pub const MEDIAN_TIME_PAST_WINDOW: usize = 11;
/// Consensus-fixed mining working-set ceiling (two INT8 matrices + INT32 output).
pub const MAX_MINING_WORKING_SET_BYTES: usize = 512 * 1024 * 1024;
/// Consensus ceiling on total paid-job MACs re-executed per block.
/// `POUW_MATRIX_DIM=64` fallback is 262_144 MACs; cap is 32x fallback
/// (~8.4M MACs) so a block of max-size claims cannot stall verifiers.
pub const MAX_JOB_MACS_PER_BLOCK: u64 = 8_388_608;
/// Maximum reorg depth (blocks). Deeper forks need manual checkpoint, not auto-reorg.
/// Set to the challenge window (720 blocks / ~12h) so bonded outputs stay safe.
pub const MAX_REORG_DEPTH: u64 = 720;

/// Most MACs one claim can cost: a maximum-shape payload (`MAX_JOB_DIM` cubed,
/// `MAX_JOB_LAYERS` layers). A challenge re-executes the challenged claim's
/// payload, so it is charged this much against the per-block budget.
pub const MAX_JOB_MACS_PER_CLAIM: u64 = 4_194_304;

/// Deterministic MACs for one `ComputeJobPayload`: `dim^3` per layer.
pub fn job_macs(payload: &ComputeJobPayload) -> u64 {
    (payload.dim as u64)
        .saturating_mul(payload.dim as u64)
        .saturating_mul(payload.dim as u64)
        .saturating_mul(payload.layers as u64)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PouwMode {
    FallbackGemm,
    PaidJob { job_txid: Hash, output_hash: Hash },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotCheck {
    pub row: u32,
    pub col: u32,
    pub value: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PouwCertificate {
    pub mode: PouwMode,
    pub matrix_dim: u32,
    pub output_commitment: Hash,
    pub spot_checks: Vec<SpotCheck>,
    pub work_hash: Hash,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockHeader {
    pub height: u64,
    pub prev_hash: Hash,
    pub merkle_root: Hash,
    pub timestamp: u64,
    pub difficulty_target: Hash,
    pub nonce: u64,
    pub pouw_cert: PouwCertificate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub header: BlockHeader,
    pub txs: Vec<Transaction>,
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

fn encode_mode(out: &mut Vec<u8>, mode: &PouwMode) {
    match mode {
        PouwMode::FallbackGemm => out.push(0),
        PouwMode::PaidJob {
            job_txid,
            output_hash,
        } => {
            out.push(1);
            put_hash(out, job_txid);
            put_hash(out, output_hash);
        }
    }
}

impl BlockHeader {
    /// Hash of the header fields and the work-defining certificate fields
    /// (`mode`, `matrix_dim`) that select the deterministic GEMM workload.
    ///
    /// Committing to `mode` prevents relabelling a mined `FallbackGemm` header as
    /// `PaidJob`; the certificate's output-derived fields cannot be part of the
    /// seed because they are computed from it.
    pub fn work_seed(&self) -> Hash {
        let mut out = Vec::new();
        out.extend_from_slice(b"PRLT-WORK-SEED-V2");
        put_u64(&mut out, self.height);
        put_hash(&mut out, &self.prev_hash);
        put_hash(&mut out, &self.merkle_root);
        put_u64(&mut out, self.timestamp);
        put_hash(&mut out, &self.difficulty_target);
        put_u64(&mut out, self.nonce);
        encode_mode(&mut out, &self.pouw_cert.mode);
        put_u32(&mut out, self.pouw_cert.matrix_dim);
        *blake3::hash(&out).as_bytes()
    }

    /// Canonical, versioned binary encoding of the complete header.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let cert = &self.pouw_cert;
        let mut out = Vec::new();
        out.extend_from_slice(b"PRLT-HEADER-V2");
        put_u64(&mut out, self.height);
        put_hash(&mut out, &self.prev_hash);
        put_hash(&mut out, &self.merkle_root);
        put_u64(&mut out, self.timestamp);
        put_hash(&mut out, &self.difficulty_target);
        put_u64(&mut out, self.nonce);
        encode_mode(&mut out, &cert.mode);
        put_u32(&mut out, cert.matrix_dim);
        put_hash(&mut out, &cert.output_commitment);
        put_u32(&mut out, cert.spot_checks.len() as u32);
        for check in &cert.spot_checks {
            put_u32(&mut out, check.row);
            put_u32(&mut out, check.col);
            out.extend_from_slice(&check.value.to_le_bytes());
        }
        put_hash(&mut out, &cert.work_hash);
        out
    }

    pub fn block_hash(&self) -> Hash {
        *blake3::hash(&self.canonical_bytes()).as_bytes()
    }
}

/// Canonical encoded size of a full block (header + transactions).
pub fn block_size_bytes(block: &Block) -> usize {
    block.header.canonical_bytes().len()
        + 4
        + block
            .txs
            .iter()
            .map(|tx| canonical_tx_bytes(tx).len())
            .sum::<usize>()
}

fn fixed_mul(a: u128, b: u128) -> u128 {
    (a * b) >> 32
}

fn fixed_pow(mut base: u128, mut exp: u64) -> u128 {
    let mut acc = DECAY_SCALE;
    while exp > 0 {
        if exp & 1 == 1 {
            acc = fixed_mul(acc, base);
        }
        base = fixed_mul(base, base);
        exp >>= 1;
    }
    acc
}

/// Integer-only smooth emission: fixed-point per-block decay, a 30k-block
/// linear launch ramp, and a permanent 10 PRLT tail. No floating point, so every
/// architecture computes the same reward.
pub fn block_reward(height: u64) -> u64 {
    let factor = fixed_pow(DECAY_PER_BLOCK, height);
    let decayed = ((INITIAL_BLOCK_REWARD as u128 * factor) >> 32) as u64;
    let reward = decayed.max(TAIL_BLOCK_REWARD);
    if height < LAUNCH_RAMP_BLOCKS {
        ((reward as u128 * height as u128) / LAUNCH_RAMP_BLOCKS as u128) as u64
    } else {
        reward
    }
}

/// Analytic integer upper bound for cumulative decay emission before the tail:
/// `initial * scale / (scale - decay)`. Used by the supply test.
pub fn decay_curve_total() -> u128 {
    (INITIAL_BLOCK_REWARD as u128 * DECAY_SCALE) / (DECAY_SCALE - DECAY_PER_BLOCK)
}

/// Sum of the decayed (non-tail) curve over `blocks` blocks, using the closed form.
pub fn decayed_emission_sum(blocks: u64) -> u128 {
    let factor = fixed_pow(DECAY_PER_BLOCK, blocks);
    ((INITIAL_BLOCK_REWARD as u128) * (DECAY_SCALE - factor)) / (DECAY_SCALE - DECAY_PER_BLOCK)
}

/// Simple Merkle-style root over transaction IDs.
pub fn compute_merkle_root(txs: &[Transaction]) -> Hash {
    if txs.is_empty() {
        return [0u8; 32];
    }
    let mut layer: Vec<Hash> = txs.iter().map(|t| t.txid()).collect();
    while layer.len() > 1 {
        let mut next = Vec::with_capacity(layer.len().div_ceil(2));
        for pair in layer.chunks(2) {
            let mut h = blake3::Hasher::new();
            h.update(&pair[0]);
            h.update(pair.get(1).unwrap_or(&pair[0]));
            next.push(*h.finalize().as_bytes());
        }
        layer = next;
    }
    layer[0]
}

/// Deterministically generate two N x N INT8 matrices (A, B) from `seed` using BLAKE3 XOF.
pub fn generate_matrices(seed: &Hash, dim: u32) -> (Vec<i8>, Vec<i8>) {
    let n = dim as usize;
    let total = n * n;
    let mut a = vec![0i8; total];
    let mut b = vec![0i8; total];
    generate_matrices_into(seed, dim, &mut a, &mut b);
    (a, b)
}

/// Like [`generate_matrices`], but writes into caller-owned buffers, so mining
/// loops can reuse allocations across nonce batches.
pub fn generate_matrices_into(seed: &Hash, dim: u32, a: &mut [i8], b: &mut [i8]) {
    let n = dim as usize;
    let total = n * n;
    // The copy below is raw: a short slice would write out of bounds in release
    // builds. This is a safe, public function, so the length must be a hard
    // requirement, not a debug assertion.
    assert_eq!(
        a.len(),
        total,
        "matrix A buffer must be dim*dim = {total} bytes"
    );
    assert_eq!(
        b.len(),
        total,
        "matrix B buffer must be dim*dim = {total} bytes"
    );
    let mut buf = vec![0u8; total * 2];
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"POUW_INT8_GEMM_V1");
    hasher.update(seed);
    hasher.finalize_xof().fill(&mut buf);
    // i8 and u8 have identical layout, so copy the bytes without per-element
    // conversion (the XOF buffer is the only temporary allocation).
    // SAFETY: same size and alignment; the bytes are valid for both types.
    unsafe {
        std::ptr::copy_nonoverlapping(buf.as_ptr(), a.as_mut_ptr() as *mut u8, total);
        std::ptr::copy_nonoverlapping(buf.as_ptr().add(total), b.as_mut_ptr() as *mut u8, total);
    }
}

/// Derive deterministic spot-check `(row, col)` indices via Fiat-Shamir.
pub fn derive_spot_check_indices(
    work_seed: &Hash,
    output_commitment: &Hash,
    dim: u32,
    count: usize,
) -> Vec<(u32, u32)> {
    let mut buf = vec![0u8; count * 8];
    let mut h = blake3::Hasher::new();
    h.update(b"POUW_SPOT_CHECK_V1");
    h.update(work_seed);
    h.update(output_commitment);
    h.finalize_xof().fill(&mut buf);

    buf.as_chunks::<8>()
        .0
        .iter()
        .map(|c| {
            let r = u32::from_le_bytes(c[0..4].try_into().unwrap()) % dim;
            let col = u32::from_le_bytes(c[4..8].try_into().unwrap()) % dim;
            (r, col)
        })
        .collect()
}

/// Compute `work_hash = BLAKE3(work_seed || output_commitment)`.
pub fn compute_work_hash(work_seed: &Hash, output_commitment: &Hash) -> Hash {
    let mut h = blake3::Hasher::new();
    h.update(work_seed);
    h.update(output_commitment);
    *h.finalize().as_bytes()
}

/// O(N) dot-product verification for a single entry C[row, col] = sum_k A[row, k] * B[k, col].
pub fn compute_spot_check_dot(a: &[i8], b: &[i8], dim: u32, row: u32, col: u32) -> i32 {
    let n = dim as usize;
    let r = row as usize;
    let c = col as usize;
    let mut acc: i32 = 0;
    for k in 0..n {
        let av = a[r * n + k] as i32;
        let bv = b[k * n + c] as i32;
        acc = acc.wrapping_add(av.wrapping_mul(bv));
    }
    acc
}

/// Verify a block header's PoUW certificate in O(N * SPOT_CHECK_COUNT) time,
/// without enforcing the difficulty target. Returns the recomputed `work_hash`.
///
/// Used for pool share validation, where a share must be a genuine PoUW output
/// but need not meet the network difficulty.
pub fn verify_pouw_work(header: &BlockHeader) -> Result<Hash> {
    let work_hash = verify_certificate_shape_and_work_hash(header)?;
    let seed = header.work_seed();
    let (a, b) = generate_matrices(&seed, header.pouw_cert.matrix_dim);
    verify_spot_checks(header, &seed, &a, &b)?;
    Ok(work_hash)
}

/// Shape checks and the `work_hash` recomputation, shared by every entry point.
/// This part needs no matrices, so a full verification can run it first and then
/// generate one matrix pair for both the spot checks and the commitment.
fn verify_certificate_shape_and_work_hash(header: &BlockHeader) -> Result<Hash> {
    let cert = &header.pouw_cert;
    ensure!(
        cert.matrix_dim == POUW_MATRIX_DIM,
        "matrix_dim must be {POUW_MATRIX_DIM}, got {}",
        cert.matrix_dim
    );
    // Exactly SPOT_CHECK_COUNT: extra, unverified entries would still be hashed
    // into the block id, letting anyone relabel a mined header without new work.
    ensure!(
        cert.spot_checks.len() == SPOT_CHECK_COUNT,
        "expected exactly {SPOT_CHECK_COUNT} spot checks, got {}",
        cert.spot_checks.len()
    );

    let seed = header.work_seed();
    let expected_work_hash = compute_work_hash(&seed, &cert.output_commitment);
    ensure!(cert.work_hash == expected_work_hash, "work_hash mismatch");
    Ok(expected_work_hash)
}

/// The spot-check half of verification, with the matrices already generated.
fn verify_spot_checks(header: &BlockHeader, seed: &Hash, a: &[i8], b: &[i8]) -> Result<()> {
    let cert = &header.pouw_cert;
    let expected_indices = derive_spot_check_indices(
        seed,
        &cert.output_commitment,
        cert.matrix_dim,
        SPOT_CHECK_COUNT,
    );

    for (i, (er, ec)) in expected_indices.into_iter().enumerate() {
        let sc = &cert.spot_checks[i];
        ensure!(
            sc.row == er && sc.col == ec,
            "spot check index mismatch at {i}"
        );
        let expected_val = compute_spot_check_dot(a, b, cert.matrix_dim, er, ec);
        ensure!(
            sc.value == expected_val,
            "spot check value mismatch at ({er}, {ec}): got {}, expected {expected_val}",
            sc.value
        );
    }
    Ok(())
}

/// Verify a block header's PoUW certificate in O(N * SPOT_CHECK_COUNT) time.
pub fn verify_pouw_certificate(header: &BlockHeader) -> Result<()> {
    let work_hash = verify_pouw_work(header)?;
    ensure!(
        work_hash <= header.difficulty_target,
        "work_hash does not meet difficulty target"
    );
    Ok(())
}

/// Full (O(N^3)) CPU GEMM used when a node must verify a complete output commitment.
pub fn gemm_full_cpu(a: &[i8], b: &[i8], dim: u32) -> Vec<i32> {
    let n = dim as usize;
    let mut c = vec![0i32; n * n];
    for r in 0..n {
        for col in 0..n {
            c[r * n + col] = compute_spot_check_dot(a, b, dim, r as u32, col as u32);
        }
    }
    c
}

pub fn hash_i32_output(values: &[i32]) -> Hash {
    let mut h = blake3::Hasher::new();
    h.update(b"PRLT-I32-OUTPUT-V1");
    // One buffer, one update: per-value `update` calls dominated mining time
    // (61 us vs ~2 us for 16 KiB in one pass at the 64x64 dimension).
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    h.update(&bytes);
    *h.finalize().as_bytes()
}

fn hash_i32s(values: &[i32]) -> Hash {
    hash_i32_output(values)
}

/// Returns `Ok(true)` when the header's claimed commitment does not match the
/// GEMM output re-executed from its seed, meaning the miner forged the commitment.
///
/// This is the proof predicate for the block-reward challenge game.
pub fn commitment_is_forged(header: &BlockHeader) -> Result<bool> {
    let seed = header.work_seed();
    let dim = header.pouw_cert.matrix_dim;
    ensure!(
        dim == POUW_MATRIX_DIM,
        "matrix_dim must be {POUW_MATRIX_DIM}, got {dim}"
    );
    let (a, b) = generate_matrices(&seed, dim);
    Ok(!commitment_matches(
        &a,
        &b,
        dim,
        &header.pouw_cert.output_commitment,
    ))
}

/// Re-execute the full GEMM on generated matrices and compare its hash with a
/// claimed commitment.
fn commitment_matches(a: &[i8], b: &[i8], dim: u32, commitment: &Hash) -> bool {
    let output = gemm_full_cpu(a, b, dim);
    hash_i32s(&output) == *commitment
}

/// Full verification of a header whose shape and `work_hash` already checked out.
///
/// One matrix pair serves both halves: the spot checks and the commitment
/// re-execution used to generate it separately, doubling the XOF cost of every
/// full verification.
fn verify_full_with_one_matrix_pair(header: &BlockHeader) -> Result<()> {
    let seed = header.work_seed();
    let cert = &header.pouw_cert;
    let (a, b) = generate_matrices(&seed, cert.matrix_dim);
    verify_spot_checks(header, &seed, &a, &b)?;
    ensure!(
        commitment_matches(&a, &b, cert.matrix_dim, &cert.output_commitment),
        "full GEMM commitment mismatch at height {}",
        header.height
    );
    Ok(())
}

/// Full work verification without the network difficulty check. Used by pools:
/// a share must be a genuine full GEMM under the easier share target.
pub fn verify_pouw_full_work(header: &BlockHeader) -> Result<Hash> {
    let work_hash = verify_certificate_shape_and_work_hash(header)?;
    verify_full_with_one_matrix_pair(header)?;
    Ok(work_hash)
}

/// Full consensus verification: re-execute the entire GEMM and compare the output
/// commitment, then apply the normal certificate and difficulty checks.
pub fn verify_pouw_full(header: &BlockHeader) -> Result<()> {
    let work_hash = verify_certificate_shape_and_work_hash(header)?;
    ensure!(
        work_hash <= header.difficulty_target,
        "work_hash does not meet difficulty target"
    );
    verify_full_with_one_matrix_pair(header)?;
    Ok(())
}

pub const TARGET_BLOCK_TIME_SECS: u64 = 60;
pub const LWMA_WINDOW: usize = 60;

/// Consensus-fixed GEMM dimension for block certificates.
///
/// Miners cannot choose this: a smaller dimension would make blocks nearly free
/// while still earning full work credit, and a larger one would inflate credit.
pub const POUW_MATRIX_DIM: u32 = 64;

/// Cumulative chain work for a 256-bit target: `floor(2^256 / (target + 1))`,
/// saturating at `u128::MAX` for targets harder than the representable range.
pub fn target_to_work(target: &Hash) -> u128 {
    let target = U256::from_big_endian(target);
    let divisor = if target == U256::MAX {
        U256::MAX
    } else {
        target + U256::one()
    };
    let work = U256::MAX / divisor;
    if work > U256::from(u128::MAX) {
        u128::MAX
    } else {
        work.low_u128()
    }
}

/// Effective chain work for a block header. Chain weight is PoW-only: the
/// `PaidJob` label never earns extra fork-choice weight.
pub fn block_work(header: &BlockHeader) -> u128 {
    target_to_work(&header.difficulty_target)
}

/// Median timestamp of the last 11 headers (median-time-past).
pub fn median_time_past(headers: &[BlockHeader]) -> Option<u64> {
    if headers.is_empty() {
        return None;
    }
    let start = headers.len().saturating_sub(MEDIAN_TIME_PAST_WINDOW);
    let mut times: Vec<u64> = headers[start..].iter().map(|h| h.timestamp).collect();
    times.sort_unstable();
    Some(times[times.len() / 2])
}

/// Linearly Weighted Moving Average (LWMA) difficulty retargeting.
/// Returns the next `difficulty_target` given recent headers ordered oldest -> newest.
///
/// `next = average target of the window x weighted solve time / expected`,
/// with recent solve times weighted more. The ratio is applied to the window's
/// average target, not to the last block's: applying it to the last target
/// re-applies the whole window's correction at every block, so difficulty
/// compounds (about 30% per block on the first 2026-12-10 testnet) and overshoots
/// in both directions.
pub fn retarget_difficulty_target(
    recent_headers: &[BlockHeader],
    target_block_time_secs: u64,
) -> Hash {
    let Some(last) = recent_headers.last() else {
        let mut easy = [0xffu8; 32];
        easy[0] = 0x1f;
        return easy;
    };

    if recent_headers.len() < 2 {
        return last.difficulty_target;
    }

    let window_start = recent_headers.len().saturating_sub(LWMA_WINDOW + 1);
    let slice = &recent_headers[window_start..];
    let n = slice.len() - 1;
    // Solve times are heavy-tailed, so a cap several times the target keeps a rare
    // very long block from biasing the average. The lever that mattered for the
    // difficulty-collapse attack is `MAX_FUTURE_DRIFT_SECS`: with a two-block-time
    // allowance a miner can bank only about one maximum-solve step, not twenty.
    let max_solve = target_block_time_secs.saturating_mul(6).max(1);

    let mut weighted_solve: u128 = 0;
    let mut weight_sum: u128 = 0;
    let mut target_sum = U512::zero();
    for i in 1..=n {
        target_sum += U512::from(U256::from_big_endian(&slice[i].difficulty_target));
        let dt = slice[i]
            .timestamp
            .saturating_sub(slice[i - 1].timestamp)
            .clamp(1, max_solve);
        let w = i as u128;
        weighted_solve += dt as u128 * w;
        weight_sum += w;
    }

    let expected = (target_block_time_secs.max(1) as u128) * weight_sum;
    let (num, den) = if weighted_solve.saturating_mul(2) < expected {
        (1u64, 2u64)
    } else if weighted_solve > expected.saturating_mul(2) {
        (2u64, 1u64)
    } else {
        (weighted_solve.max(1) as u64, expected.max(1) as u64)
    };

    // n <= LWMA_WINDOW, so the sum of n 256-bit targets times a u64 fits in 512 bits.
    let average = target_sum / U512::from(n as u64);
    let next = average * U512::from(num) / U512::from(den);
    let clamped = if next > U512::from(U256::MAX) {
        U256::MAX
    } else if next.is_zero() {
        U256::one()
    } else {
        let mut buf = [0u8; 64];
        next.to_big_endian(&mut buf);
        U256::from_big_endian(&buf[32..])
    };

    let mut out = [0u8; 32];
    clamped.to_big_endian(&mut out);
    out
}

/// Integer requantisation for the normative v2 tensor contract in
/// `docs/INFERENCE_SPEC.md` section 1:
/// `y = clamp((acc * M) >> S, -128, 127)`, with an `i64` intermediate and an
/// arithmetic (round-toward-negative-infinity) shift. The current v1 job
/// runner keeps its `(acc >> 8) as i8` truncation until a payload version
/// commits `M` and `S`.
pub fn requantize_i32(acc: i32, m: u32, s: u8) -> i8 {
    assert!(s <= 31, "requantisation shift {s} outside 0..=31");
    let product = (acc as i64) * (m as i64);
    (product >> s).clamp(i8::MIN as i64, i8::MAX as i64) as i8
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobExecution {
    pub output_hash: Hash,
    pub output: Vec<i32>,
    /// One commitment per layer, oldest first.
    pub layer_roots: Vec<Hash>,
}

/// Deterministic CPU reference execution of a multi-layer job. Consensus uses
/// this to prove claims and challenges; GPU miners must match it bit-for-bit.
pub fn execute_compute_job_cpu(payload: &ComputeJobPayload) -> Result<JobExecution> {
    payload.validate()?;
    let mut current_b = payload.input_b.clone();
    let mut layer_roots = Vec::with_capacity(payload.layers as usize);
    let mut last_c = Vec::new();

    for _ in 0..payload.layers {
        last_c = gemm_full_cpu(&payload.weights_a, &current_b, payload.dim);
        layer_roots.push(hash_i32s(&last_c));
        current_b = last_c.iter().map(|&v| (v >> 8) as i8).collect();
    }

    let output_hash = *layer_roots
        .last()
        .ok_or_else(|| anyhow::anyhow!("job must commit to at least one layer"))?;
    Ok(JobExecution {
        output_hash,
        output: last_c,
        layer_roots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mined_header(height: u64, timestamp: u64, target: Hash, mode: PouwMode) -> BlockHeader {
        let dim = POUW_MATRIX_DIM;
        let mut header = BlockHeader {
            height,
            prev_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp,
            difficulty_target: target,
            nonce: 42,
            pouw_cert: PouwCertificate {
                mode,
                matrix_dim: dim,
                output_commitment: [0u8; 32],
                spot_checks: vec![],
                work_hash: [0u8; 32],
            },
        };
        let seed = header.work_seed();
        let (a, b) = generate_matrices(&seed, dim);
        let output = gemm_full_cpu(&a, &b, dim);
        let commitment = hash_i32s(&output);
        let indices = derive_spot_check_indices(&seed, &commitment, dim, SPOT_CHECK_COUNT);
        let n = dim as usize;
        header.pouw_cert.spot_checks = indices
            .into_iter()
            .map(|(row, col)| SpotCheck {
                row,
                col,
                value: output[(row as usize) * n + (col as usize)],
            })
            .collect();
        header.pouw_cert.output_commitment = commitment;
        header.pouw_cert.work_hash = compute_work_hash(&seed, &commitment);
        header
    }

    #[test]
    fn test_wrong_matrix_dim_is_rejected() {
        let mut header = mined_header(1, 100, [0xff; 32], PouwMode::FallbackGemm);
        header.pouw_cert.matrix_dim = 8;
        let err = verify_pouw_certificate(&header).unwrap_err().to_string();
        assert!(err.contains("matrix_dim"), "unexpected error: {err}");
    }

    #[test]
    fn test_extra_spot_checks_cannot_malleate_block_hash() {
        let header = mined_header(1, 100, [0xff; 32], PouwMode::FallbackGemm);
        verify_pouw_full(&header).unwrap();
        let mut padded = header.clone();
        padded.pouw_cert.spot_checks.push(SpotCheck {
            row: 0,
            col: 0,
            value: 12345,
        });
        assert_ne!(padded.block_hash(), header.block_hash());
        let err = verify_pouw_full(&padded).unwrap_err().to_string();
        assert!(err.contains("exactly"), "unexpected error: {err}");
    }

    /// A miner cannot collapse the target by stamping blocks ahead of the clock.
    ///
    /// The greedy strategy stamps every block as late as the rules allow
    /// (`now + MAX_FUTURE_DRIFT_SECS`) while blocks are found at the target rate.
    /// Because the allowance shifts every timestamp by the same amount, the
    /// measured solve time stays at the target and the difficulty holds. With the
    /// old two-hour allowance a miner could bank that budget into a long run of
    /// maximum solve times and ease the target repeatedly; the two-block-time
    /// bound leaves room for roughly one such step, not twenty.
    #[test]
    fn test_greedy_timestamps_cannot_collapse_difficulty() {
        let mut target = [0u8; 32];
        target[0] = 0x01;
        let base = BlockHeader {
            height: 0,
            prev_hash: [0u8; 32],
            merkle_root: [0u8; 32],
            timestamp: 1_700_000_000,
            difficulty_target: target,
            nonce: 0,
            pouw_cert: PouwCertificate {
                mode: PouwMode::FallbackGemm,
                matrix_dim: POUW_MATRIX_DIM,
                output_commitment: [0u8; 32],
                spot_checks: vec![],
                work_hash: [0u8; 32],
            },
        };
        let mut headers = vec![base.clone()];
        let mut prev_target = target;
        let mut worst_step = 1u8;
        for height in 1..=60u64 {
            // Blocks arrive every target block time; the miner stamps at the
            // furthest instant the drift bound allows.
            let wall_clock = base.timestamp + height * TARGET_BLOCK_TIME_SECS;
            let stamp = wall_clock + MAX_FUTURE_DRIFT_SECS;
            let next = retarget_difficulty_target(&headers, TARGET_BLOCK_TIME_SECS);
            let eased = (U256::from_big_endian(&next) / U256::from_big_endian(&prev_target))
                .min(U256::from(u8::MAX))
                .as_u64() as u8;
            worst_step = worst_step.max(eased);
            let mut header = base.clone();
            header.height = height;
            header.timestamp = stamp;
            header.difficulty_target = next;
            headers.push(header);
            prev_target = next;
        }
        assert!(
            worst_step <= 2,
            "one retarget step eased the target {worst_step}x"
        );
        let total = U256::from_big_endian(&prev_target) / U256::from_big_endian(&target);
        assert!(
            total <= U256::from(4u8),
            "60 blocks of greedy timestamps eased the target {total}x"
        );
    }

    /// `DECAY_PER_BLOCK` is a 32-bit fixed-point rounding of 2^(-1/2,000,000),
    /// so the realized half-life is 1,999,358 blocks rather than exactly the
    /// published 2,000,000. This pins the two together: a typo in the decay
    /// factor would move the half-life and fail here.
    #[test]
    fn test_decay_factor_matches_the_published_half_life() {
        let product = fixed_pow(DECAY_PER_BLOCK, HALVING_INTERVAL_BLOCKS);
        let half = DECAY_SCALE / 2;
        // Within a tenth of a percent: the constant's own rounding is 0.02 %.
        let tolerance = half / 1_000;
        assert!(
            product.abs_diff(half) <= tolerance,
            "DECAY_PER_BLOCK realizes {product}, not about {half} at block {HALVING_INTERVAL_BLOCKS}"
        );
        // Realized half-life: N blocks bring the factor to `product`, so the
        // block count that reaches 0.5 is N * ln(0.5) / ln(product).
        let realized = (HALVING_INTERVAL_BLOCKS as f64 * (0.5f64).ln()
            / (product as f64 / DECAY_SCALE as f64).ln())
        .round() as u64;
        assert!(
            realized.abs_diff(HALVING_INTERVAL_BLOCKS) < HALVING_INTERVAL_BLOCKS / 100,
            "realized half-life {realized} is too far from {HALVING_INTERVAL_BLOCKS}"
        );
    }

    #[test]
    fn test_emission_schedule_is_integer_and_hits_1b() {
        assert_eq!(block_reward(0), 0, "launch ramp starts at zero");
        assert_eq!(
            block_reward(LAUNCH_RAMP_BLOCKS),
            ((INITIAL_BLOCK_REWARD as u128 * fixed_pow(DECAY_PER_BLOCK, LAUNCH_RAMP_BLOCKS)) >> 32)
                as u64,
            "after the ramp the decayed schedule is paid in full"
        );
        assert_eq!(block_reward(u64::MAX), TAIL_BLOCK_REWARD);

        // The decay curve alone sums to ~1.001B PRLT; the permanent tail is
        // intentionally uncapped and stacks on top (documented in ARCHITECTURE §5).
        let total = decay_curve_total() / BASE_UNITS_PER_PRLT as u128;
        assert!(
            (1_000_000_000..1_010_000_000).contains(&total),
            "decay curve total {total} outside 1B band"
        );

        // Ten-year emission (5,256,000 blocks) is ~839M PRLT with the 347 start.
        let ten_year = decayed_emission_sum(5_256_000) / BASE_UNITS_PER_PRLT as u128;
        assert!(
            (820_000_000..860_000_000).contains(&ten_year),
            "10-year emission {ten_year} outside expected band"
        );

        // Integer determinism spot checks.
        let a = block_reward(1_234_567);
        let b = block_reward(1_234_567);
        assert_eq!(a, b);
    }

    #[test]
    fn test_pouw_spot_check_verification() {
        let header = mined_header(1, 100, [0xff; 32], PouwMode::FallbackGemm);
        verify_pouw_certificate(&header).unwrap();
        verify_pouw_full(&header).unwrap();
    }

    #[test]
    fn test_work_seed_binds_mode_and_dimension() {
        let fallback = mined_header(1, 100, [0xff; 32], PouwMode::FallbackGemm);
        let mut paid = fallback.clone();
        paid.pouw_cert.mode = PouwMode::PaidJob {
            job_txid: [1u8; 32],
            output_hash: [2u8; 32],
        };
        assert_ne!(fallback.work_seed(), paid.work_seed());
        assert!(verify_pouw_certificate(&paid).is_err());

        let mut resized = fallback.clone();
        resized.pouw_cert.matrix_dim = 32;
        assert_ne!(fallback.work_seed(), resized.work_seed());
    }

    #[test]
    fn test_block_work_has_no_mode_bonus() {
        let mut target = [0xffu8; 32];
        target[0] = 0x10;
        let fallback = mined_header(1, 1000, target, PouwMode::FallbackGemm);
        let paid = mined_header(
            1,
            1000,
            target,
            PouwMode::PaidJob {
                job_txid: [1u8; 32],
                output_hash: [2u8; 32],
            },
        );
        assert_eq!(block_work(&paid), block_work(&fallback));
    }

    #[test]
    fn test_lwma_retarget_faster_and_slower_blocks() {
        let mut target = [0xffu8; 32];
        target[0] = 0x10;

        let fast: Vec<BlockHeader> = (0..=5)
            .map(|i| mined_header(i, 1000 + i * 10, target, PouwMode::FallbackGemm))
            .collect();
        let harder = retarget_difficulty_target(&fast, 60);
        assert!(harder < target);

        let slow: Vec<BlockHeader> = (0..=5)
            .map(|i| mined_header(i, 1000 + i * 180, target, PouwMode::FallbackGemm))
            .collect();
        let easier = retarget_difficulty_target(&slow, 60);
        assert!(easier > target);
    }

    /// Header with only the fields the retarget reads set.
    fn timed_header(base: &BlockHeader, height: u64, timestamp: u64, target: Hash) -> BlockHeader {
        BlockHeader {
            height,
            timestamp,
            difficulty_target: target,
            ..base.clone()
        }
    }

    fn work_of(target: &Hash) -> u128 {
        target_to_work(target)
    }

    #[test]
    fn test_lwma_holds_steady_at_target_block_time() {
        let mut target = [0xffu8; 32];
        target[0] = 0x00;
        target[1] = 0x10;
        let base = mined_header(0, 0, target, PouwMode::FallbackGemm);
        let headers: Vec<BlockHeader> = (0..=LWMA_WINDOW as u64)
            .map(|i| timed_header(&base, i, 1_000 + i * 60, target))
            .collect();
        assert_eq!(retarget_difficulty_target(&headers, 60), target);
    }

    /// The regression behind the 2026-12-11 testnet reset: a correction must
    /// not be applied again on top of the previous block's corrected target.
    #[test]
    fn test_lwma_does_not_compound_corrections() {
        let mut target = [0xffu8; 32];
        target[0] = 0x00;
        target[1] = 0x10;
        let base = mined_header(0, 0, target, PouwMode::FallbackGemm);
        // A full window of 45 s blocks at one target: the next target is 3/4.
        let mut headers: Vec<BlockHeader> = (0..=LWMA_WINDOW as u64)
            .map(|i| timed_header(&base, i, 1_000 + i * 45, target))
            .collect();
        let first = retarget_difficulty_target(&headers, 60);
        let ratio = |t: &Hash| work_of(&target) as f64 / work_of(t) as f64;
        assert!((ratio(&first) - 0.75).abs() < 0.01, "{}", ratio(&first));
        // Five more 45 s blocks, each at the target the rule asked for. The
        // window still says "too fast" by about the same amount, so the
        // target stays near 3/4 instead of compounding to (3/4)^6 = 0.18.
        for _ in 0..5 {
            let next = retarget_difficulty_target(&headers, 60);
            let last = headers.last().unwrap();
            headers.push(timed_header(
                &base,
                last.height + 1,
                last.timestamp + 45,
                next,
            ));
        }
        let sixth = retarget_difficulty_target(&headers, 60);
        assert!(ratio(&sixth) > 0.65, "compounded to {}", ratio(&sixth));
    }

    /// One miner at a constant rate with random (exponential) solve times:
    /// difficulty stays near the rate x 60 s and the mean block time near 60 s.
    #[test]
    fn test_lwma_is_stable_at_constant_hashrate() {
        let rate = 331_000f64; // attempts per second (a GTX 1080)
        let ideal = rate * 60.0;
        let mut start = [0u8; 32];
        (U256::MAX / U256::from(ideal as u64 / 8)).to_big_endian(&mut start);
        let base = mined_header(0, 0, start, PouwMode::FallbackGemm);
        let mut headers = vec![timed_header(&base, 0, 1_000_000, start)];
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let (mut solve_sum, mut counted) = (0u64, 0u64);
        let (mut lo, mut hi) = (f64::MAX, 0f64);
        for h in 1..1_200u64 {
            let from = headers.len().saturating_sub(LWMA_WINDOW + 1);
            let target = retarget_difficulty_target(&headers[from..], 60);
            let work = work_of(&target) as f64;
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let u = ((rng >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
            let solve = ((-u.ln()) * work / rate).max(1.0) as u64;
            let ts = headers.last().unwrap().timestamp + solve;
            headers.push(timed_header(&base, h, ts, target));
            if h >= 300 {
                solve_sum += solve;
                counted += 1;
                lo = lo.min(work / ideal);
                hi = hi.max(work / ideal);
            }
        }
        let mean = solve_sum as f64 / counted as f64;
        assert!((50.0..75.0).contains(&mean), "mean block time {mean:.1}s");
        assert!(
            lo > 0.4 && hi < 2.5,
            "difficulty ranged {lo:.2}x..{hi:.2}x of ideal"
        );
    }

    #[test]
    fn test_lwma_handles_full_256_bit_targets() {
        // A target whose low 192 bits are non-0xff; the old implementation only
        // kept the top 64 bits and would have lost this precision.
        let mut target = [0x11u8; 32];
        target[0] = 0x00;
        target[1] = 0x00;
        target[2] = 0x7f;
        let headers: Vec<BlockHeader> = (0..=LWMA_WINDOW)
            .map(|i| {
                mined_header(
                    i as u64,
                    1_000 + i as u64 * 30,
                    target,
                    PouwMode::FallbackGemm,
                )
            })
            .collect();
        let next = retarget_difficulty_target(&headers, 60);
        assert_ne!(next, target);
        assert!(next < target, "fast blocks must make the target harder");
        // The low bytes participate: the new target is not just a top-8-byte edit.
        assert!(next[8..].iter().any(|&b| b != 0));
    }

    #[test]
    fn test_median_time_past() {
        let headers: Vec<BlockHeader> = (0..=12)
            .map(|i| mined_header(i, 1_000 + i * 10, [0xff; 32], PouwMode::FallbackGemm))
            .collect();
        assert_eq!(median_time_past(&headers), Some(1_070));
        assert_eq!(median_time_past(&[]), None);
    }

    #[test]
    fn test_working_set_is_below_512mb() {
        let n = POUW_MATRIX_DIM as usize;
        let working_set = n * n * 2 // two INT8 matrices
            + n * n * 4; // INT32 output
        assert!(working_set <= MAX_MINING_WORKING_SET_BYTES);
    }

    /// Property check for the integer-only requantisation in INFERENCE_SPEC
    /// section 1: random `(acc, M, S)` triples must match a scalar reference
    /// computed in `i128` with the same floor shift and clamp. No floating point.
    #[test]
    fn test_requantize_matches_scalar_reference() {
        let scalar_reference = |acc: i32, m: u32, s: u8| -> i8 {
            let product = acc as i128 * m as i128;
            let shifted = product >> s;
            shifted.clamp(i8::MIN as i128, i8::MAX as i128) as i8
        };
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let r = next();
            let acc = (r as i32).wrapping_mul(0x9e37_79b1_u32 as i32);
            let m = (next() as u32).max(1);
            let s = (next() % 32) as u8;
            assert_eq!(
                requantize_i32(acc, m, s),
                scalar_reference(acc, m, s),
                "acc={acc} m={m} s={s}"
            );
        }
        // Extremes exercise the i64 product and both clamp directions.
        for (acc, m, s) in [
            (i32::MIN, u32::MAX, 31),
            (i32::MAX, u32::MAX, 31),
            (i32::MIN, 1, 0),
            (i32::MAX, 1, 0),
            (-1, 1, 8),
            (-128, 1, 0),
            (127, 1, 0),
        ] {
            assert_eq!(requantize_i32(acc, m, s), scalar_reference(acc, m, s));
        }
    }

    #[test]
    fn test_job_payload_bounds_are_enforced() {
        let too_many_layers = ComputeJobPayload {
            dim: 1,
            layers: utxo::MAX_JOB_LAYERS + 1,
            weights_a: vec![1],
            input_b: vec![1],
        };
        assert!(too_many_layers.validate().is_err());

        let too_wide = ComputeJobPayload {
            dim: utxo::MAX_JOB_DIM + 1,
            layers: 1,
            weights_a: vec![1; ((utxo::MAX_JOB_DIM + 1) * (utxo::MAX_JOB_DIM + 1)) as usize],
            input_b: vec![1; ((utxo::MAX_JOB_DIM + 1) * (utxo::MAX_JOB_DIM + 1)) as usize],
        };
        assert!(too_wide.validate().is_err());

        let valid = ComputeJobPayload {
            dim: 1,
            layers: 1,
            weights_a: vec![1],
            input_b: vec![1],
        };
        assert!(valid.validate().is_ok());
    }

    #[test]
    fn test_job_execution_matches_gpu_reference_shape() {
        let dim = 16u32;
        let (a, b) = generate_matrices(&[7u8; 32], dim);
        let payload = ComputeJobPayload {
            dim,
            layers: 3,
            weights_a: a,
            input_b: b,
        };
        let execution = execute_compute_job_cpu(&payload).unwrap();
        assert_eq!(execution.layer_roots.len(), 3);
        assert_eq!(
            execution.output_hash,
            *execution.layer_roots.last().unwrap()
        );
        assert_eq!(execution.output.len(), (dim * dim) as usize);
    }

    #[test]
    fn test_job_macs_cap_covers_max_claim_but_rejects_batch() {
        // Single max claim: 64^3 * 16 = 4M MACs, under 8.4M cap.
        let max_single = (64u64).pow(3) * 16;
        assert!(max_single <= MAX_JOB_MACS_PER_BLOCK);
        assert_eq!(
            job_macs(&ComputeJobPayload {
                dim: 64,
                layers: 16,
                weights_a: vec![],
                input_b: vec![],
            }),
            max_single
        );
        assert_eq!(max_single, MAX_JOB_MACS_PER_CLAIM);
        // Two max claims exactly fill the cap; three exceed it.
        assert!(max_single * 2 <= MAX_JOB_MACS_PER_BLOCK);
        assert!(max_single * 3 > MAX_JOB_MACS_PER_BLOCK);
        assert_eq!(
            job_macs(&ComputeJobPayload {
                dim: 1,
                layers: 1,
                weights_a: vec![],
                input_b: vec![],
            }),
            1
        );
    }
}
