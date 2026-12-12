# Pearlite (`PRLT`) PoUW Protocol Specification

## 1. Design Principles

1. **Bit-Exact Cross-Vendor Determinism:** Floating-point arithmetic (`FP8`/`FP16`/`FP32`) varies slightly across GPU vendors, architectures, and compiler flags (FMA fusion, rounding modes). Consensus-critical PoUW **must not** rely on hardware-specific FP rounding. All PoUW matrix verification uses **wrapping `INT8 × INT8 → INT32` integer arithmetic**, which is bit-exact across NVIDIA, AMD, Intel, Apple Silicon, and CPU reference implementations.
2. **No Tunable Work Parameters:** The work per attempt is fixed by the consensus matrix dimension $N$ ($N^3$ MACs), and a block is valid when `work_hash <= difficulty_target`. Miners cannot choose a parameter that changes their odds.
3. **Cheap Full Verification:** At the consensus dimension $N = 64$, re-running the whole GEMM costs about 262k MACs, so every node verifies every block in full. Spot checks are kept as a fast pre-filter.

---

## 2. Fallback PoUW (`FallbackGemm`)

When no paid `JobEscrow` tasks are available, miners compute a deterministic $N \times N$ integer GEMM:

1. **Seed Derivation:**
   $$\text{seed} = \text{BLAKE3}(\texttt{"PRLT-WORK-SEED-V2"} \parallel \text{height} \parallel \text{prev\_hash} \parallel \text{merkle\_root} \parallel \text{timestamp} \parallel \text{difficulty\_target} \parallel \text{nonce} \parallel \text{mode} \parallel \text{matrix\_dim})$$
   Fields use the canonical binary encoding, so the work mode and dimension cannot be changed after mining.
2. **Matrix Generation:**
   `A` and `B` ($N \times N$ `i8` matrices) are expanded deterministically from `seed` via `BLAKE3` XOF (`"POUW_INT8_GEMM_V1" || seed`).
3. **GPU Execution:**
   The miner computes $C = A \times B$ in `i32` (wrapping arithmetic) and hashes the row-major output buffer:
   $$\text{output\_commitment} = \text{BLAKE3}(\texttt{"PRLT-I32-OUTPUT-V1"} \parallel C)$$
4. **Work Check:**
   $$\text{work\_hash} = \text{BLAKE3}(\text{seed} \parallel \text{output\_commitment})$$
   The block is valid if $\text{work\_hash} \le \text{difficulty\_target}$.
5. **Fiat-Shamir Spot-Checks ($O(N)$ Verification):**
   To make guessing a random `output_commitment` costly, `SPOT_CHECK_COUNT` (8) `(row, col)` indices are derived deterministically from `BLAKE3("POUW_SPOT_CHECK_V1" || seed || output_commitment)`.
   The miner includes `C[row, col]` for each index, and a certificate must contain exactly 8 entries. Any node can check an entry in $O(N)$ time by computing that single row-column dot product.

### 2.1 Soundness Model

Because `output_commitment` is derived from the full GEMM output, the $O(N)$ spot-check path alone is **not** a proof of full computation: a dishonest miner could pick an arbitrary commitment, derive the 8 indices from it, and compute only those 8 dot products ($8N$ MACs instead of $N^3$). The test `test_forged_commitment_passes_light_check_but_fails_full_check` demonstrates exactly that.

Consensus therefore **does not rely on spot checks alone**:

* **Work dimension fixed by consensus:** `POUW_MATRIX_DIM = 64` is enforced, so the workload cannot be shrunk.
* **Full verification on block acceptance (default):** `consensus::verify_pouw_full` recomputes the entire $64^3$ GEMM and compares `BLAKE3(C)` against `output_commitment`. At $N=64$ that is ~262k MACs (sub-millisecond on a CPU), so every node runs it inside `storage::ChainStore::commit_block` and during reorg validation. A forged commitment is rejected deterministically (`test_forged_commitment_is_rejected_at_commit`).
* **Bonded block-reward challenge game:** every mined coinbase pays into `OutputLock::BlockReward`, spendable by the miner only after `CHALLENGE_WINDOW`. During that window anyone can submit `TxKind::BlockChallenge { block_height }`, which spends the bond. Consensus validates the challenge by re-executing the challenged block and requiring `consensus::commitment_is_forged(header) == true`; an invalid challenge is rejected (`invalid: commitment is correct`). Successfully slashed bonds are paid to the challenger, so colluding miners cannot keep rewards for forged work.
* **Full verification is mandatory:** every production node re-executes the block
  GEMM and every job claim. The bonded challenge game is defense-in-depth, not a
  substitute for local verification. There is no production "light" mode.
* **Auditing tool:** `node verify` re-executes every historical block from disk and re-checks its commitment.

Evidence: `test_fallback_block_challenge_slashes_forgery` (the test-only light-verification path accepts a forged block, the challenge slashes it, and a challenge against an honest block is rejected), `test_block_reward_bond_prevents_early_spend`, `test_block_challenge_requires_verified_fraud`, and `test_watcher_detects_forged_block_commitment` (the watcher publishes the challenge and caches audited heights).

---

## 3. Paid AI Compute Lifecycle (`JobEscrow` → `JobClaim` → `Challenge`)

Paid compute works on the UTXO ledger without general smart contracts:

1. **Submission (`JobEscrow`):** A buyer locks `amount` tokens in an output specifying `model_hash`, `input_hash`, `work_units`, `expiry_height`, and `buyer_pubkey_hash`.
2. **Execution & Claim (`JobClaim`):** The node that will mine the block (a solo `run --mine` node, or a Stratum-PRLT pool in its work template) executes the inference and includes a `JobClaim` with `output_hash`, one BLAKE3 `layer_roots` commitment per layer, and the bounded payload itself (`MAX_JOB_DIM = 64`, `MAX_JOB_LAYERS = 16`). The chain re-executes the payload and checks every root; the escrowed amount (minus the 5% burn) moves into a `ChallengeLocked` miner bond for exactly `CHALLENGE_WINDOW`. A pool's bond is locked to the pool address, and `pool-payout` splits it among that block's shares with the block reward.
3. **Proved Verification (`Challenge`):** During `CHALLENGE_WINDOW`, a verifier names a layer and adds a `MIN_CHALLENGE_BOND`. Consensus re-executes the payload; the challenge is accepted only if that layer's committed root does not match. A random/differing hash is not proof, an invalid challenge is rejected, and a proved challenge pays the claim plus the bond to the challenger.
4. **Expiry Refund (`JobRefund`):** If no miner claims the job before `expiry_height`, the buyer reclaims their locked tokens in full. The 5% protocol fee is charged when a job is claimed, not when it is refunded: a refund buys no compute, and a claimed escrow leaves the set, so at most one fee is ever charged per escrow.

### 3.1 Relay rules

* The buyer broadcasts the `JobEscrow` first, then the job payload. Nodes accept a relayed payload only while an open escrow (confirmed or in the mempool) pays for it, and drop payloads whose escrow is gone when the registry is full.
* A node that connects (or restarts) asks a peer for its pending transactions once it has caught up with that peer's tip, and receives them oldest first with the payloads of open jobs. Every node also saves its pending transactions next to its chain data every 5 s and reloads them at start; each is validated again against the current tip.
* A `JobClaim` reveals the job result. Nodes never relay claims and refuse claims from peers, so another miner cannot copy a result and re-sign it. The claim becomes public only inside the block that includes it.
