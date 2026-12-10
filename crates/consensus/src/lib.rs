use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use utxo::{Hash, Transaction};

pub const SPOT_CHECK_COUNT: usize = 8;

/// Decimal places in one PRLT. Amounts are stored as integer minor units ("nacre").
pub const DECIMALS: u32 = 6;
/// Base units ("nacre") per whole PRLT (`10^DECIMALS`). 1 PRLT = 1,000,000 nacre.
pub const BASE_UNITS_PER_PRLT: u64 = 1_000_000;
/// Initial block reward: 50 PRLT in nacre.
pub const INITIAL_BLOCK_REWARD: u64 = 50 * BASE_UNITS_PER_PRLT;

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

impl BlockHeader {
    /// Hash of header fields excluding `pouw_cert`, used to seed the deterministic GEMM workload.
    pub fn work_seed(&self) -> Hash {
        let mut h = blake3::Hasher::new();
        h.update(&self.height.to_le_bytes());
        h.update(&self.prev_hash);
        h.update(&self.merkle_root);
        h.update(&self.timestamp.to_le_bytes());
        h.update(&self.difficulty_target);
        h.update(&self.nonce.to_le_bytes());
        *h.finalize().as_bytes()
    }

    pub fn block_hash(&self) -> Hash {
        let bytes = serde_json::to_vec(self).expect("header serialization cannot fail");
        *blake3::hash(&bytes).as_bytes()
    }
}

/// Smooth per-block decay emission (no discrete halving cliffs).
pub fn block_reward(height: u64) -> u64 {
    // Decays ~50% over 2,000,000 blocks smoothly.
    let decay = (height as f64) / 2_000_000.0;
    ((INITIAL_BLOCK_REWARD as f64) * 0.5_f64.powf(decay)).max(1.0) as u64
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
    let mut buf = vec![0u8; total * 2];
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"POUW_INT8_GEMM_V1");
    hasher.update(seed);
    hasher.finalize_xof().fill(&mut buf);

    let a = buf[..total].iter().map(|&b| b as i8).collect();
    let b = buf[total..].iter().map(|&b| b as i8).collect();
    (a, b)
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
    let cert = &header.pouw_cert;
    ensure!(
        cert.matrix_dim == POUW_MATRIX_DIM,
        "matrix_dim must be {POUW_MATRIX_DIM}, got {}",
        cert.matrix_dim
    );
    ensure!(
        cert.spot_checks.len() >= SPOT_CHECK_COUNT,
        "insufficient spot checks"
    );

    let seed = header.work_seed();
    let expected_work_hash = compute_work_hash(&seed, &cert.output_commitment);
    ensure!(cert.work_hash == expected_work_hash, "work_hash mismatch");

    let expected_indices = derive_spot_check_indices(
        &seed,
        &cert.output_commitment,
        cert.matrix_dim,
        SPOT_CHECK_COUNT,
    );
    let (a, b) = generate_matrices(&seed, cert.matrix_dim);

    for (i, (er, ec)) in expected_indices.into_iter().enumerate() {
        let sc = &cert.spot_checks[i];
        ensure!(
            sc.row == er && sc.col == ec,
            "spot check index mismatch at {i}"
        );
        let expected_val = compute_spot_check_dot(&a, &b, cert.matrix_dim, er, ec);
        ensure!(
            sc.value == expected_val,
            "spot check value mismatch at ({er}, {ec}): got {}, expected {expected_val}",
            sc.value
        );
    }

    Ok(expected_work_hash)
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

/// Returns `Ok(true)` when the header's claimed commitment does not match the
/// GEMM output re-executed from its seed — i.e. the miner forged the commitment.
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
    let output = gemm_full_cpu(&a, &b, dim);
    let mut h = blake3::Hasher::new();
    for v in &output {
        h.update(&v.to_le_bytes());
    }
    let commitment = *h.finalize().as_bytes();
    Ok(commitment != header.pouw_cert.output_commitment)
}

/// Full consensus verification: re-execute the entire GEMM and compare the output
/// commitment, then apply the normal certificate and difficulty checks.
///
/// At `POUW_MATRIX_DIM = 64` this costs ~262k MACs, which is affordable for every
/// node per block, and it removes the forgery gap in the O(N) spot-check path.
pub fn verify_pouw_full(header: &BlockHeader) -> Result<()> {
    verify_pouw_certificate(header)?;
    ensure!(
        !commitment_is_forged(header)?,
        "full GEMM commitment mismatch at height {}",
        header.height
    );
    Ok(())
}

pub const TARGET_BLOCK_TIME_SECS: u64 = 60;
pub const LWMA_WINDOW: usize = 10;

/// Consensus-fixed GEMM dimension for block certificates.
///
/// Miners cannot choose this: a smaller dimension would make blocks nearly free
/// while still earning full work credit, and a larger one would inflate credit.
pub const POUW_MATRIX_DIM: u32 = 64;

/// Approximate cumulative chain work for a given 256-bit target (using top 64 bits).
pub fn target_to_work(target: &Hash) -> u128 {
    let prefix = u64::from_be_bytes(target[..8].try_into().unwrap()).max(1);
    u128::MAX / (prefix as u128)
}

/// Effective chain work for a block header.
/// `PaidJob` blocks receive a 2x work-credit bonus to incentivize real AI compute over fallback GEMM.
pub fn block_work(header: &BlockHeader) -> u128 {
    let base = target_to_work(&header.difficulty_target);
    match header.pouw_cert.mode {
        PouwMode::PaidJob { .. } => base.saturating_mul(2),
        PouwMode::FallbackGemm => base,
    }
}

/// Linearly Weighted Moving Average (LWMA) difficulty retargeting.
/// Returns the next `difficulty_target` given recent headers ordered oldest -> newest.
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
    let max_solve = target_block_time_secs.saturating_mul(6).max(1);

    let mut weighted_solve: u128 = 0;
    let mut weight_sum: u128 = 0;
    for i in 1..=n {
        let dt = slice[i]
            .timestamp
            .saturating_sub(slice[i - 1].timestamp)
            .clamp(1, max_solve);
        let w = i as u128;
        weighted_solve += dt as u128 * w;
        weight_sum += w;
    }

    let expected = (target_block_time_secs.max(1) as u128) * weight_sum;
    let ratio = ((weighted_solve as f64) / (expected as f64)).clamp(0.5, 2.0);

    let prefix = u64::from_be_bytes(last.difficulty_target[..8].try_into().unwrap()).max(1);
    let new_prefix = ((prefix as f64) * ratio).clamp(1.0, u64::MAX as f64) as u64;

    let mut next = [0xffu8; 32];
    next[..8].copy_from_slice(&new_prefix.to_be_bytes());
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wrong_matrix_dim_is_rejected() {
        let dim = 8u32; // smaller than the consensus dimension: trivial work
        let mut header = BlockHeader {
            height: 1,
            prev_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 100,
            difficulty_target: [0xff; 32],
            nonce: 0,
            pouw_cert: PouwCertificate {
                mode: PouwMode::FallbackGemm,
                matrix_dim: dim,
                output_commitment: [0u8; 32],
                spot_checks: vec![],
                work_hash: [0u8; 32],
            },
        };
        let err = verify_pouw_certificate(&header).unwrap_err().to_string();
        assert!(err.contains("matrix_dim"), "unexpected error: {err}");
        header.pouw_cert.matrix_dim = POUW_MATRIX_DIM;
        // Now it fails for a different reason (no spot checks), not the dimension.
        let err = verify_pouw_certificate(&header).unwrap_err().to_string();
        assert!(!err.contains("matrix_dim"), "unexpected error: {err}");
    }

    #[test]
    fn test_emission_schedule_totals() {
        // Current curve: 50 PRLT/block, 60 s blocks, halving every 2,000,000 blocks.
        assert_eq!(block_reward(0), INITIAL_BLOCK_REWARD);
        assert_eq!(block_reward(0), 50 * BASE_UNITS_PER_PRLT);

        // Sum the first 10 years (~5,256,000 blocks at 60 s) of base units.
        // Analytic value is ~120.9M PRLT; keep a 2% band.
        let mut total: u128 = 0;
        for height in 0..5_256_000u64 {
            total += block_reward(height) as u128;
        }
        let tokens = total as f64 / BASE_UNITS_PER_PRLT as f64;
        assert!(
            (118_000_000.0..123_000_000.0).contains(&tokens),
            "10-year emission {tokens:.1}M outside expected band"
        );
    }

    #[test]
    fn test_pouw_spot_check_verification() {
        let dim = POUW_MATRIX_DIM;
        let mut header = BlockHeader {
            height: 1,
            prev_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 100,
            difficulty_target: [0xff; 32],
            nonce: 42,
            pouw_cert: PouwCertificate {
                mode: PouwMode::FallbackGemm,
                matrix_dim: dim,
                output_commitment: [0u8; 32],
                spot_checks: vec![],
                work_hash: [0u8; 32],
            },
        };

        let seed = header.work_seed();
        let (a, b) = generate_matrices(&seed, dim);
        let n = dim as usize;
        let mut c = vec![0i32; n * n];
        for r in 0..n {
            for col in 0..n {
                c[r * n + col] = compute_spot_check_dot(&a, &b, dim, r as u32, col as u32);
            }
        }
        let mut h = blake3::Hasher::new();
        for v in &c {
            h.update(&v.to_le_bytes());
        }
        let commitment = *h.finalize().as_bytes();
        let indices = derive_spot_check_indices(&seed, &commitment, dim, SPOT_CHECK_COUNT);
        let spot_checks = indices
            .into_iter()
            .map(|(row, col)| SpotCheck {
                row,
                col,
                value: c[(row as usize) * n + (col as usize)],
            })
            .collect();

        header.pouw_cert.output_commitment = commitment;
        header.pouw_cert.spot_checks = spot_checks;
        header.pouw_cert.work_hash = compute_work_hash(&seed, &commitment);

        verify_pouw_certificate(&header).unwrap();
    }

    fn dummy_header(height: u64, timestamp: u64, target: Hash) -> BlockHeader {
        BlockHeader {
            height,
            prev_hash: [0u8; 32],
            merkle_root: [0u8; 32],
            timestamp,
            difficulty_target: target,
            nonce: 0,
            pouw_cert: PouwCertificate {
                mode: PouwMode::FallbackGemm,
                matrix_dim: 8,
                output_commitment: [0u8; 32],
                spot_checks: vec![],
                work_hash: [0u8; 32],
            },
        }
    }

    #[test]
    fn test_lwma_retarget_faster_and_slower_blocks() {
        let mut target = [0xffu8; 32];
        target[0] = 0x10;

        // Fast blocks (10s vs 60s target) -> target should decrease (harder)
        let fast: Vec<BlockHeader> = (0..=5)
            .map(|i| dummy_header(i, 1000 + i * 10, target))
            .collect();
        let harder = retarget_difficulty_target(&fast, 60);
        assert!(harder < target);

        // Slow blocks (180s vs 60s target) -> target should increase (easier)
        let slow: Vec<BlockHeader> = (0..=5)
            .map(|i| dummy_header(i, 1000 + i * 180, target))
            .collect();
        let easier = retarget_difficulty_target(&slow, 60);
        assert!(easier > target);
    }

    #[test]
    fn test_paid_job_block_work_priority() {
        let mut target = [0xffu8; 32];
        target[0] = 0x10;
        let fallback = dummy_header(1, 1000, target);
        let mut paid = fallback.clone();
        paid.pouw_cert.mode = PouwMode::PaidJob {
            job_txid: [1u8; 32],
            output_hash: [2u8; 32],
        };
        assert_eq!(block_work(&paid), block_work(&fallback).saturating_mul(2));
    }
}
