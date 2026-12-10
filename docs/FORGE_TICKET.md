# Forge Transcript Ticket (P2 research design)

Status: **design only, not consensus**. P2 is not required for the Phase 4
testnet, but this document fixes the Pearlite-native construction so the work
does not drift back into Pearl's names or its FP8-only path.

## 1. Goal

Make buyer GEMM tiles *be* the mining lottery, instead of a synthetic matrix
that is merely AI-shaped. The chain must still verify work without trusting the
buyer, the miner, or a TEE.

## 2. Construction (INT8, cross-vendor)

1. **Job commitment.** `JobEscrow` commits `model_hash`, `input_hash`,
   `work_units`, `min_vram_mb`, and the tile shape. The payload is stored
   on-chain (redb) and in the content-addressed blob store.
2. **Seed.** `forge_seed = BLAKE3("PRLT-FORGE-V1" || prev_hash || merkle_root ||
   job_txid || tile_index || miner_nonce)`.
3. **Noise.** Derive a low-rank integer noise pair `E = EL · ER` from
   `forge_seed` with a keyed BLAKE3 XOF. `EL` is uniform 6-bit; `ER` is a
   choice matrix with one `+1` and one `-1` per column. Entries and noise stay
   in `i8` after addition.
4. **Compute.** The miner computes the noised tile product with the existing
   `INT8 × INT8 → INT32` kernel, block-wise, and hashes the **transcript** (or
   each intermediate) with BLAKE3. The ticket opens when
   `BLAKE3(transcript, key=forge_seed) <= target`.
5. **Denoise.** The verifier removes the low-rank noise in `O(n²r)` and checks
   the transcript commitment and the final tile. A winning ticket reveals only
   the tile position, shape, input/output commitments, and a Merkle path — not
   the whole model.
6. **Useful output.** The denoised tile is the buyer's result. Payment is the
   escrowed fee (95% to the miner, 5% burned); chain weight stays PoW-only.

## 3. What must be proved before code

- **INT8 noise security.** The published analysis is for floating-point
  accumulation. Pearlite must show that an `i8` tile cannot be approximated
  without doing the work, including for low-rank inputs and adversarial buyers.
- **Sensitivity rule.** Removing any single noise entry must change the product
  (the INT8 analogue of the Ding sensitivity condition). The verifier must be
  cheaper than re-running the full tile.
- **Transcript binding.** No relabelling, partial-transcript replay, or
  tile-position grinding.
- **Data availability.** The claim is invalid if the payload or output blob is
  missing; `JobClaim` already requires the on-chain payload.
- **No hardware lock-in.** The kernel remains `INT8 × INT8 → INT32`; FP8,
  Hopper/Blackwell-only instructions, and vendor tensor cores are out of scope.

## 4. Explicit non-goals

- No Pearl names (`cuPOW`, `NoisyGEMM`, `Jackpot`, `grain`, cert versions).
- No FP8 consensus path.
- No claim that provenance is verified until buyer tiles actually open the
  lottery. Until then the product is described as **GPU PoW + verifiable INT8
  compute marketplace**.
- No TEE attestation as a consensus substitute.

## 5. Gating tests

1. A forged ticket with a valid-looking transcript fails full verification.
2. A ticket for a different tile/job cannot be replayed.
3. A low-rank adversarial input still requires the tile work.
4. GPU and CPU transcripts are bit-identical.
5. A buyer can verify the denoised tile without receiving the full model.
