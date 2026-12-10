//! Forge transcript ticket prototype (P2 research).
//!
//! This module is **not wired into block acceptance**. It implements the
//! deterministic pieces of the Pearlite-native forge ticket so the design can be
//! tested and reviewed:
//!
//! * seed = BLAKE3(domain || chain_seed || job_txid || tile position || nonce)
//! * low-rank integer noise derived from the seed
//! * a noised transcript commitment and a denoised output commitment
//! * a ticket hash bound to the job, tile, nonce, transcript and output
//!
//! Before activation, the INT8 noise security analysis in `docs/FORGE_TICKET.md`
//! must show that producing a valid ticket requires the tile work.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use utxo::Hash;

use crate::{compute_spot_check_dot, gemm_full_cpu, generate_matrices, hash_i32_output, SpotCheck};

pub const FORGE_DOMAIN: &[u8] = b"PRLT-FORGE-V1";
pub const FORGE_MAX_RANK: u32 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeParams {
    pub job_txid: Hash,
    pub tile_row: u32,
    pub tile_col: u32,
    pub nonce: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeTicket {
    pub params: ForgeParams,
    pub dim: u32,
    pub rank: u32,
    pub transcript_commitment: Hash,
    pub output_commitment: Hash,
    pub work_hash: Hash,
}

fn hash_u32(h: &mut blake3::Hasher, value: u32) {
    h.update(&value.to_le_bytes());
}

fn hash_u64(h: &mut blake3::Hasher, value: u64) {
    h.update(&value.to_le_bytes());
}

/// Domain-separated seed for one ticket attempt.
pub fn forge_seed(chain_seed: &Hash, params: &ForgeParams) -> Hash {
    let mut h = blake3::Hasher::new();
    h.update(FORGE_DOMAIN);
    h.update(chain_seed);
    h.update(&params.job_txid);
    hash_u32(&mut h, params.tile_row);
    hash_u32(&mut h, params.tile_col);
    hash_u64(&mut h, params.nonce);
    *h.finalize().as_bytes()
}

/// Deterministic low-rank integer noise `E = EL * ER`. `EL` is uniform 6-bit
/// `[-32, 31]`; `ER` has one `+1` and one `-1` per column (a choice matrix).
pub fn forge_noise(seed: &Hash, dim: u32, rank: u32) -> Result<(Vec<i8>, Vec<i8>)> {
    ensure!(dim > 0 && dim <= 256, "invalid forge dimension");
    ensure!(rank > 0 && rank <= FORGE_MAX_RANK, "invalid forge rank");
    let d = dim as usize;
    let r = rank as usize;
    let mut buf = vec![0u8; d * r + r * d + d];
    let mut h = blake3::Hasher::new();
    h.update(b"PRLT-FORGE-NOISE-V1");
    h.update(seed);
    h.finalize_xof().fill(&mut buf);

    let el = buf[..d * r]
        .iter()
        .map(|&b| (b % 64) as i8 - 32)
        .collect::<Vec<i8>>();

    let mut er = vec![0i8; r * d];
    for col in 0..d {
        let a = buf[d * r + col] as usize % r;
        let delta = 1 + (buf[d * r + d + col] as usize % (r.saturating_sub(1).max(1)));
        let b = (a + delta) % r;
        er[a * d + col] = 1;
        if b != a {
            er[b * d + col] = -1;
        }
    }
    Ok((el, er))
}

fn add_noise(base: &[i32], el: &[i8], er: &[i8], dim: u32, rank: u32) -> Vec<i32> {
    let d = dim as usize;
    let r = rank as usize;
    let mut out = base.to_vec();
    for row in 0..d {
        for col in 0..d {
            let mut noise = 0i32;
            for k in 0..r {
                noise = noise
                    .wrapping_add((el[row * r + k] as i32).wrapping_mul(er[k * d + col] as i32));
            }
            out[row * d + col] = out[row * d + col].wrapping_add(noise);
        }
    }
    out
}

fn ticket_hash(
    seed: &Hash,
    params: &ForgeParams,
    dim: u32,
    rank: u32,
    transcript: &Hash,
    output: &Hash,
) -> Hash {
    let mut h = blake3::Hasher::new();
    h.update(b"PRLT-FORGE-TICKET-V1");
    h.update(seed);
    h.update(&params.job_txid);
    hash_u32(&mut h, params.tile_row);
    hash_u32(&mut h, params.tile_col);
    hash_u64(&mut h, params.nonce);
    hash_u32(&mut h, dim);
    hash_u32(&mut h, rank);
    h.update(transcript);
    h.update(output);
    *h.finalize().as_bytes()
}

/// Compute the noised transcript and denoised output for one ticket attempt.
/// Returns `(transcript_commitment, output_commitment)`.
pub fn forge_transcript(
    chain_seed: &Hash,
    params: &ForgeParams,
    dim: u32,
    rank: u32,
) -> Result<(Hash, Hash)> {
    let seed = forge_seed(chain_seed, params);
    let (a, b) = generate_matrices(chain_seed, dim);
    let base = gemm_full_cpu(&a, &b, dim);
    let (el, er) = forge_noise(&seed, dim, rank)?;
    let noised = add_noise(&base, &el, &er, dim, rank);
    Ok((hash_i32_output(&noised), hash_i32_output(&base)))
}

/// Mine one forge ticket at `nonce`. The caller supplies the target; a valid
/// ticket requires `work_hash <= target`.
pub fn try_forge(
    chain_seed: &Hash,
    params: ForgeParams,
    dim: u32,
    rank: u32,
    target: &Hash,
) -> Result<Option<ForgeTicket>> {
    let (transcript_commitment, output_commitment) =
        forge_transcript(chain_seed, &params, dim, rank)?;
    let seed = forge_seed(chain_seed, &params);
    let work_hash = ticket_hash(
        &seed,
        &params,
        dim,
        rank,
        &transcript_commitment,
        &output_commitment,
    );
    if work_hash <= *target {
        Ok(Some(ForgeTicket {
            params,
            dim,
            rank,
            transcript_commitment,
            output_commitment,
            work_hash,
        }))
    } else {
        Ok(None)
    }
}

/// Verify a forge ticket from its public parameters. This is the prototype
/// consensus predicate; it is not called by `commit_block` yet.
pub fn verify_forge_ticket(chain_seed: &Hash, ticket: &ForgeTicket, target: &Hash) -> Result<()> {
    ensure!(ticket.dim > 0, "invalid dim");
    ensure!(
        ticket.rank > 0 && ticket.rank <= FORGE_MAX_RANK,
        "invalid rank"
    );
    ensure!(
        ticket.work_hash <= *target,
        "forge ticket does not meet target"
    );
    let (transcript, output) =
        forge_transcript(chain_seed, &ticket.params, ticket.dim, ticket.rank)?;
    ensure!(
        transcript == ticket.transcript_commitment,
        "forge transcript commitment mismatch"
    );
    ensure!(
        output == ticket.output_commitment,
        "forge output commitment mismatch"
    );
    let seed = forge_seed(chain_seed, &ticket.params);
    ensure!(
        ticket_hash(
            &seed,
            &ticket.params,
            ticket.dim,
            ticket.rank,
            &ticket.transcript_commitment,
            &ticket.output_commitment
        ) == ticket.work_hash,
        "forge ticket hash mismatch"
    );
    Ok(())
}

/// Convenience for tests/tools: compute one spot check of the denoised output.
pub fn forge_spot_check(
    chain_seed: &Hash,
    _params: &ForgeParams,
    dim: u32,
    row: u32,
    col: u32,
) -> i32 {
    let (a, b) = generate_matrices(chain_seed, dim);
    compute_spot_check_dot(&a, &b, dim, row, col)
}

/// A spot-check structure compatible with the existing certificate type.
pub fn forge_spot_checks(chain_seed: &Hash, dim: u32, indices: &[(u32, u32)]) -> Vec<SpotCheck> {
    let (a, b) = generate_matrices(chain_seed, dim);
    indices
        .iter()
        .map(|&(row, col)| SpotCheck {
            row,
            col,
            value: compute_spot_check_dot(&a, &b, dim, row, col),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(job: u8, nonce: u64) -> ForgeParams {
        ForgeParams {
            job_txid: [job; 32],
            tile_row: 0,
            tile_col: 0,
            nonce,
        }
    }

    #[test]
    fn test_noise_and_transcript_are_deterministic() {
        let chain_seed = [7u8; 32];
        let p = params(1, 42);
        let n1 = forge_noise(&forge_seed(&chain_seed, &p), 8, 4).unwrap();
        let n2 = forge_noise(&forge_seed(&chain_seed, &p), 8, 4).unwrap();
        assert_eq!(n1, n2);
        let t1 = forge_transcript(&chain_seed, &p, 8, 4).unwrap();
        let t2 = forge_transcript(&chain_seed, &p, 8, 4).unwrap();
        assert_eq!(t1, t2);
        assert_ne!(t1.0, t1.1, "noisy transcript must differ from clean output");
    }

    #[test]
    fn test_ticket_verifies_and_is_bound_to_job_and_tile() {
        let chain_seed = [9u8; 32];
        let target = [0xffu8; 32];
        let ticket = try_forge(&chain_seed, params(1, 7), 8, 4, &target)
            .unwrap()
            .unwrap();
        verify_forge_ticket(&chain_seed, &ticket, &target).unwrap();

        // Same ticket cannot be replayed for a different job.
        let mut other_job = ticket.clone();
        other_job.params.job_txid = [2u8; 32];
        assert!(verify_forge_ticket(&chain_seed, &other_job, &target).is_err());

        // Or a different tile.
        let mut other_tile = ticket.clone();
        other_tile.params.tile_row = 1;
        assert!(verify_forge_ticket(&chain_seed, &other_tile, &target).is_err());
    }

    #[test]
    fn test_forged_transcript_is_rejected() {
        let chain_seed = [3u8; 32];
        let target = [0xffu8; 32];
        let mut ticket = try_forge(&chain_seed, params(4, 1), 8, 4, &target)
            .unwrap()
            .unwrap();
        ticket.transcript_commitment[0] ^= 1;
        let err = verify_forge_ticket(&chain_seed, &ticket, &target)
            .unwrap_err()
            .to_string();
        assert!(err.contains("transcript"), "unexpected error: {err}");
    }

    #[test]
    fn test_hard_target_does_not_open() {
        let chain_seed = [5u8; 32];
        let hard = [0u8; 32];
        assert!(try_forge(&chain_seed, params(1, 0), 8, 4, &hard)
            .unwrap()
            .is_none());
    }

    #[test]
    fn test_spot_check_helper_matches_gemm() {
        let chain_seed = [6u8; 32];
        let checks = forge_spot_checks(&chain_seed, 8, &[(0, 0), (3, 5)]);
        let (a, b) = generate_matrices(&chain_seed, 8);
        assert_eq!(checks[0].value, compute_spot_check_dot(&a, &b, 8, 0, 0));
        assert_eq!(checks[1].value, compute_spot_check_dot(&a, &b, 8, 3, 5));
    }
}
