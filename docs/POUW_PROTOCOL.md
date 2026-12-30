# Pearlite Work Protocol

This document specifies the mining work function, how blocks are verified, and
the lifecycle of paid compute jobs.

## 1. Overview

* **Integer arithmetic only.** The work is a wrapping `INT8 × INT8 → INT32` matrix
  multiplication (GEMM), which gives the same result on every GPU and CPU.
* **Fixed work per attempt.** The matrix dimension is `N = 64`, or 262,144
  multiply-accumulates (MACs) per attempt. Miners cannot change any parameter that
  affects their odds.
* **Full verification.** Every node repeats the whole multiplication for every
  block.

## 2. Work function

A miner repeats these steps with a new nonce until an attempt meets the target:

1. **Seed.** Hash the canonical binary encoding of the header fields:

   ```text
   seed = BLAKE3("PRLT-WORK-SEED-V2" || height || prev_hash || merkle_root ||
                 timestamp || difficulty_target || nonce || mode || matrix_dim)
   ```

2. **Matrices.** Expand the seed into two 64×64 `i8` matrices with the BLAKE3 XOF:

   ```text
   A || B = BLAKE3-XOF("POUW_INT8_GEMM_V1" || seed)
   ```

3. **Multiply.** Compute `C = A × B` in wrapping `i32` arithmetic.
4. **Commit.** Hash the row-major output, little-endian:

   ```text
   output_commitment = BLAKE3("PRLT-I32-OUTPUT-V1" || C)
   ```

5. **Check.** The attempt succeeds when `work_hash <= difficulty_target`:

   ```text
   work_hash = BLAKE3(seed || output_commitment)
   ```

A successful certificate also carries 8 spot checks. Their positions come from
`BLAKE3-XOF("POUW_SPOT_CHECK_V1" || seed || output_commitment)`, and each entry
gives the value of `C` at that row and column.

The work function is the same for both block modes. In `PaidJob` mode the header
also names a job claimed in the block (section 4).

## 3. Verification

### 3.1 Block acceptance

A node accepts a block only if:

1. `matrix_dim` is 64 and the certificate has exactly 8 spot checks,
2. `work_hash` matches the seed and commitment and meets the target,
3. every spot check matches the dot product of its row and column,
4. the full multiplication, repeated by the node, reproduces
   `output_commitment`.

The spot checks alone do not prove the work: a miner could choose a false
commitment and compute only the 8 entries it selects. Step 4 is therefore
mandatory on every node, and there is no light-verification mode. The same checks
run during a reorg.

`node verify` repeats the full check for every block stored on disk.

### 3.2 Block challenges

Every block subsidy is bonded in a `BlockReward` output for `CHALLENGE_WINDOW`
(720 blocks). During that time anyone can submit a
`BlockChallenge { block_height }` that spends the bond. Nodes re-execute the named
block and accept the challenge only if its commitment is forged; the challenger
then receives the bond.

Challenges are a second line of defense. They do not replace full verification.

## 4. Paid jobs

A job is a `ComputeJobPayload`: a weight matrix, an input matrix, a dimension
(at most 64) and a number of layers (at most 16). The arithmetic is specified in
[INFERENCE_SPEC.md](INFERENCE_SPEC.md).

1. **Submit.** The buyer locks the payment in a `JobEscrow` output that commits to
   the job's weights and input and sets an expiry height. The CLI wallet uses an
   expiry of 100 blocks.
2. **Claim.** The node building the block, a solo miner (`run --mine`) or a pool,
   executes the job and includes a `JobClaim` with the output hash, one BLAKE3 root
   per layer and the payload. Nodes build at most one claim into each block.
3. **Verify.** Every node checks that the payload matches the escrow, re-executes
   it and compares every layer root. 5% of the payment is burned, and the rest is
   locked to the miner for `CHALLENGE_WINDOW`. For a pool, it is locked to the pool
   address and shared among the workers who earned the block.
4. **Challenge.** During the window, a `Challenge` can take the locked payment by
   naming a layer and giving its correct output hash. The challenger adds a bond of
   at least 10,000 nacre. Nodes re-execute the payload and reject the challenge if
   the claimed root is correct.
5. **Refund.** If nobody claims the job by its expiry height, the buyer reclaims the
   full amount with `JobRefund`, less the transaction fee.

### 4.1 Relay rules

* The buyer sends the escrow first and the payload second. Nodes accept a payload
  from a peer only while an open escrow, confirmed or pending, pays for it.
* Nodes never relay claims and refuse claims from peers. A claim reveals the job's
  result, so it becomes public only in the block that includes it. This prevents
  another miner from copying it.
* After syncing, a node asks its peer for pending transactions and the payloads of
  open jobs. Pending transactions are also saved next to the chain data and
  reloaded, after validation, when the node restarts.
