# Pearlite (`PRLT`) — PoUW Protocol Specification

## 1. Design Principles

1. **Bit-Exact Cross-Vendor Determinism:** Floating-point arithmetic (`FP8`/`FP16`/`FP32`) varies slightly across GPU vendors, architectures, and compiler flags (FMA fusion, rounding modes). Consensus-critical PoUW **must not** rely on hardware-specific FP rounding. All PoUW matrix verification uses **wrapping `INT8 × INT8 → INT32` integer arithmetic**, which is bit-exact across NVIDIA, AMD, Intel, Apple Silicon, and CPU reference implementations.
2. **No Tunable Game-Theory Knobs:** Unlike Pearl's `noise_rank` parameter—which allowed miners to game jackpot probabilities—work difficulty scales strictly with matrix dimension $N$ ($2N^3$ MACs) and `work_hash <= difficulty_target`.
3. **Low Verification Cost:** Full nodes must never re-run the full $O(N^3)$ matrix multiplication to validate a block.

---

## 2. Fallback PoUW (`FallbackGemm`)

When no paid `JobEscrow` tasks are available, miners compute a deterministic $N \times N$ integer GEMM:

1. **Seed Derivation:**
   $$\text{seed} = \text{BLAKE3}(\text{height} \parallel \text{prev\_hash} \parallel \text{merkle\_root} \parallel \text{timestamp} \parallel \text{difficulty\_target} \parallel \text{nonce})$$
2. **Matrix Generation:**
   `A` and `B` ($N \times N$ `i8` matrices) are expanded deterministically from `seed` via `BLAKE3` XOF (`"POUW_INT8_GEMM_V1" || seed`).
3. **GPU Execution:**
   The miner computes $C = A \times B$ in `i32` (wrapping arithmetic) and hashes the row-major output buffer:
   $$\text{output\_commitment} = \text{BLAKE3}(C)$$
4. **Work Check:**
   $$\text{work\_hash} = \text{BLAKE3}(\text{seed} \parallel \text{output\_commitment})$$
   The block is valid if $\text{work\_hash} \le \text{difficulty\_target}$.
5. **Fiat-Shamir Spot-Checks ($O(N)$ Verification):**
   To make guessing a random `output_commitment` costly, `SPOT_CHECK_COUNT` (8) `(row, col)` indices are derived deterministically from `BLAKE3("POUW_SPOT_CHECK_V1" || seed || output_commitment)`.
   The miner includes `C[row, col]` for each index. Any full node verifies each entry in $O(N)$ time by computing only that single row-column dot product.

### 2.1 Soundness Model and Known Limitation

The $O(N)$ spot-check path is a **cheap consistency filter, not a proof of full computation**. Because the spot-check indices are derived from the miner-supplied `output_commitment`, a dishonest miner can:

1. pick an arbitrary `output_commitment`,
2. derive the 8 indices from it,
3. compute only those 8 dot products ($8N$ MACs instead of $2N^3$), and
4. still pass the light check and the `work_hash <= difficulty_target` test.

This is demonstrated by the test `test_forged_commitment_passes_light_check_but_fails_full_check`.

The protocol therefore treats light verification as a **first line of defence** and provides two backstops:

* **Full verification (`O(N³)`, opt-in):** `node verify` re-executes every block's GEMM and compares the commitment (`pouw_miner::verify_pouw_full`). Any commitment forgery is detected deterministically. This is the reference implementation for auditors and for any node that wants to validate the chain trustlessly.
* **Work dimension fixed by consensus:** `POUW_MATRIX_DIM = 64` is enforced, so a miner cannot shrink the workload to make forgery cheap relative to the block reward.

**Roadmap item (not yet implemented):** turn full verification into a *challenge game* over `FallbackGemm` blocks — bond the block reward, let any verifier publish a full-computation mismatch during a challenge window, and slash the miner — so light clients remain cheap while dishonesty is economically punished. Until that exists, `FallbackGemm` security rests on honest full verifiers (as run by `node verify`).

---

## 3. Paid AI Compute Lifecycle (`JobEscrow` → `JobClaim` → `Challenge`)

To solve the **"unbought demand"** problem on a UTXO ledger without full smart contracts:

1. **Submission (`JobEscrow`):** A buyer locks `amount` tokens in an output specifying `model_hash`, `input_hash`, `work_units`, `expiry_height`, and `buyer_pubkey_hash`.
2. **Execution & Claim (`JobClaim`):** A miner fetches the quantized model/input off-chain, executes the inference, and includes a `JobClaim` transaction in a block with `output_hash`. The escrowed funds move into a `ChallengeLocked` output locked until `current_height + CHALLENGE_WINDOW`.
3. **Optimistic Verification (`Challenge`):** During `CHALLENGE_WINDOW`, any verifier node can re-run the deterministic inference. If `actual_output_hash != claimed_output_hash`, the verifier submits a `Challenge` transaction, slashing the miner's locked reward.
4. **Expiry Refund (`JobRefund`):** If no miner claims the job before `expiry_height`, the buyer reclaims their locked tokens.
