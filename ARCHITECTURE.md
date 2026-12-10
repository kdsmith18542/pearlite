# Pearlite (`PRLT`) — Protocol & Architecture Specification (Draft)

A clean-slate, Rust-native **Layer-1 Proof-of-Useful-Work (PoUW)** blockchain designed to support **cross-vendor consumer GPUs** and **real AI compute demand**, without the data-center hardware lock-in of Pearl v4 (PIP-3).

---

## 1. Key Improvements Over Pearl / PearlHash

| Area | Pearl / PearlHash (v4 / PIP-3) | This Protocol |
| :--- | :--- | :--- |
| **Hardware Support** | Pearl's draft FP8 path (PIP-3) targets Hopper/Blackwell-class profiles; the draft's exclusion of consumer/AMD cards is disputed. | **Cross-vendor baseline (`wgpu`/Vulkan)** using deterministic `INT8` matrix/tensor arithmetic—runs on NVIDIA RTX, AMD RDNA, and Intel Arc. Optional CUDA/ROCm backends for extra throughput. |
| **Useful Work Model** | Pearl's synthetic NoisyGEMM ("AI-shaped PoW"); no native on-chain buyer marketplace. | **Hybrid PoUW:** Miners prioritize **paid AI inference/compute jobs** from the mempool (`JobEscrow` UTXOs) and fall back to deterministic `INT8` GEMM when the job queue is empty. |
| **Verification Overhead** | Pearl uses Plonky2 certificates; Pearlite has not independently benchmarked their cost and does not repeat "ZK tax" claims. | **Deterministic Spot-Check + Optimistic Challenge:** Fast Freivalds/row-col spot-checks for instant block acceptance, backed by a challenge window (`ChallengeTx`) for full fraud-proof slashing on paid jobs. |
| **Game Theory** | Pearl's noise policy is being revised; unverified manipulation claims are not repeated here. | **Linear Work Scaling:** Difficulty and block weight scale strictly with verified MACs/FLOPs—no tunable noise-rank multipliers. |
| **Codebase** | Pearl is a multi-language stack; Pearlite is a single Rust workspace. | **Unified Rust Workspace** (`Cargo`) for node, consensus, UTXO state, wallet, and GPU miner. |

---

## 2. Workspace Structure
```text
pearltypeproj/
├── Cargo.toml              # Workspace root
├── ARCHITECTURE.md         # This specification
├── crates/
│   ├── utxo/               # UTXO types, transactions, native JobEscrow covenants, ML-DSA-44 signatures
│   ├── consensus/          # Block headers, PoUW certificate validation, difficulty retargeting, emission
│   ├── pouw-miner/         # Cross-vendor wgpu (Vulkan/Metal/DX12) INT8 GEMM engine, optional CUDA dp4a backend, job runner, benchmark
│   ├── storage/            # Persistent redb chain/UTXO store + content-addressed BLAKE3 blob store
│   ├── node/               # Full node, P2P gossip, JSON-RPC, Stratum-PRLT pool, challenge watcher, devnet/benchmark CLI
│   └── wallet/             # CLI wallet: keygen, balance, send, submit-job, jobs, refund-job
```

---

## 2.5 Naming and Lineage (Pearlite Is Not a Pearl Copy)

Pearl papers, whitepapers, and teardown articles are **vision and research
references only**. Pearlite reuses the *idea* (matrix-multiplication lottery
with noise, transcript-bound work) but never Pearl's product names, constants,
or protocol labels — and it deliberately diverges from Pearl v4/PIP-3 by
staying cross-vendor `INT8` instead of Hopper/Blackwell-only FP8 (AGENTS.md #2).

| Pearl's name (theirs — cite + qualify) | Pearlite's name (ours — use this in code/docs) |
| :--- | :--- |
| `cuPOW` / `NoisyGEMM` | `FallbackGemm` / `PaidJob` GEMM (`gemm_int8`, `verify_pouw_full`) |
| Jackpot policy/checks | Sensitivity rule + `BlockChallenge` / `Challenge` game (P0.2) |
| `grain` (1e-8 PRL) | **nacre** (1e-6 `PRLT`) — 1 PRLT = 1,000,000 nacre |
| `prl1p` / Taproot+P2MR address | `BLAKE3(pubkey)` address + `PqcHash` ML-DSA-44 lock (FIPS 204) |
| `pearld`, `oyster`, cert versions | `node`, `wallet`, `PouwCertificate` + `pouw_meta`-style binding |
| FP8-only mining (v4/PIP-3) | **Not ported by design** — consensus requires only `INT8×INT8→INT32` |
| pool protocol (generic Stratum) | **Stratum-PRLT** (`pool` / `pool-mine` / `pool-payout`; a share is a valid `PouwCertificate` under the network target) |
| hashrate unit | **PRLT H/s**: 1 H = 1 INT8 MAC (`N³` per attempt); never quote in Pearl's H/s |

Rule: if a Pearl term must appear (e.g. comparing designs or citing a result),
always write "Pearl's X" with the source link. New Pearlite concepts get
Pearlite-native names.

---

## 3. Ledger: UTXO with Native Compute-Job Covenants

Rather than adding a full EVM/smart-contract VM, the ledger uses a **parallelizable UTXO model** with **5 native transaction types**:

1. **`Transfer`**: Standard UTXO spend. Consensus uses **ML-DSA-44 (FIPS 204)** via `PqcHash` locks and `TxInput.sig_type`; Ed25519 is legacy-only and sunset at height 1. Addresses stay `BLAKE3(pubkey)` (32 B).
2. **`JobEscrow`**: Buyer locks `amount` tokens for a compute job:
   * `model_hash` (`[u8; 32]`): Content hash of the quantized model / weights.
   * `input_hash` (`[u8; 32]`): Hash of the prompt / input tensor batch.
   * `work_units` (`u64`): Estimated deterministic MACs/ops required.
   * `expiry_height` (`u64`): Block height after which the buyer can reclaim funds if unfulfilled.
   * `buyer_pubkey_hash` (`[u8; 32]`): Refund recipient.
   * `min_vram_mb` (`u64`): Worker VRAM budget the buyer requires (default 6 GB).
3. **`JobClaim`**: Miner references an unspent `JobEscrow` UTXO and commits `output_hash`, `layer_roots` (one BLAKE3 root per layer), and the bounded `ComputeJobPayload` itself. The chain re-executes the payload and checks every root; because the data is in the transaction, validity never depends on a node-local blob store. The escrowed amount becomes a `ChallengeLocked` miner bond for exactly `CHALLENGE_WINDOW`, minus the 5% burn.
4. **`JobRefund`**: Buyer reclaims an unfulfilled `JobEscrow` UTXO once `chain_height > expiry_height`.
5. **`Challenge { layer, actual_output_hash }`**: A verifier names one layer, adds a `MIN_CHALLENGE_BOND`, and consensus accepts the challenge only after re-executing the payload and proving the committed layer root is wrong. A random/differing hash is not proof; an invalid challenge is rejected. The challenger receives the claim plus the bond.

---

## 4. Hybrid PoUW Consensus

### 4.1 Block Header & PoUW Certificate
Each block header commits to:
* `prev_hash` (`[u8; 32]`)
* `merkle_root` (`[u8; 32]`)
* `height` (`u64`) & `timestamp` (`u64`)
* `difficulty_target` (`[u8; 32]`)
* `nonce` (`u64`)
* `pouw_cert`:
  * `mode`: `PaidJob { job_tx_id, output_hash }` or `FallbackGemm`
  * `matrix_dim` (`u32`): Dimension $N$ of the deterministic $N \times N$ `INT8 × INT8 → INT32` GEMM workload. The seed is canonical and binds `prev_hash`, `merkle_root`, `timestamp`, target, nonce, `mode`, and `matrix_dim`.
  * `spot_check_indices` & `spot_check_values`: Deterministic row/column dot-product proofs (derived via Fiat-Shamir `BLAKE3` over the output commitment) that any full node can verify in $O(N)$ time in microseconds.
  * `work_hash` (`[u8; 32]`): `BLAKE3(header_prefix || output_commitment)` which must satisfy `work_hash <= difficulty_target`.

### 4.2 Chain Weight and Validation
* Chain weight is **PoW-only**: `block_work` has no `mode` branch.
* The block subsidy must be placed in `BlockReward` outputs with `unlock_height = height + CHALLENGE_WINDOW`; a spendable coinbase lock is rejected, so the block-challenge bond cannot be skipped.
* `commit_block`/reorg are serialized in-process; duplicate inputs, same-block double spends, and fabricated genesis reorgs are rejected.
* Paid-job payloads are bounded by `MAX_JOB_DIM = 64` and `MAX_JOB_LAYERS = 16` before any CPU re-execution.
* `PaidJob` is a validated label: the header must contain exactly one `JobClaim` spending the named `job_txid` with the same `output_hash`, and the label is part of `work_seed` so a mined header cannot be relabelled.
* Full nodes re-execute every block commitment and every job claim; light nodes (`--light-verify`) rely on the bonded `BlockChallenge` / `Challenge` games, which are proved by re-execution before a slash is applied.
* Headers, transactions, and signing views use versioned canonical binary encodings (`PRLT-HEADER-V1`, `PRLT-TX-V1`, `PRLT-SIGN-V1`), not JSON hashing.

### 4.3 Why `INT8 × INT8 → INT32`?
* **Bit-Exact Cross-Vendor Determinism:** Integer accumulation (`i8 * i8 -> i32`) produces identical results across NVIDIA, AMD, Intel, and CPU verifiers—avoiding floating-point rounding drift that forces hardware whitelists.
* **AI-Aligned:** Modern quantized LLM inference (GGUF/GPTQ/AWQ `INT8`) relies heavily on `INT8` matrix multiplication.

---

## 5. Tokenomics
* **Target Block Time:** `60s` (devnet configurable down to `1–5s`).
* **Difficulty Retarget:** LWMA over `60` blocks, full 256-bit targets, median-time-past lower bound, and a +2 h future-drift limit.
* **Emission Curve:** Smooth per-block decay (no abrupt halving cliffs), with **0% premine**—100% distributed via PoUW block rewards + `JobEscrow` fees. **30,000-block linear ramp** at launch, unpaid amount not minted.
* **Max Supply:** `1,000,000,000` target for the decaying curve. Start at **347 PRLT/block**, halve smoothly every 2,000,000 blocks (integer fixed-point), plus a **10 PRLT/block permanent tail** (~0.5%/yr, intentionally uncapped). The decay-curve sum is pinned by `test_emission_schedule_is_integer_and_hits_1b`.
* **Job Fees:** 95% to miner, **5% burned** in `JobClaim` (enforced in the UTXO layer).
* **Fee Market:** 2 MB max canonical block, 10,000 txs/block, 100 job txs/block (including `BlockChallenge`), 1 nacre/byte minimum relay (fraud proofs exempt), fee-rate ordering, mempool count/byte caps with eviction and post-block revalidation.
* **Challenge Window:** `720` blocks / 12 h for block rewards and job claims; pools pay only matured outputs.
* **Decimals:** `6` (`consensus::DECIMALS`), i.e. 1 PRLT = 1,000,000 **nacre** (the minor unit; never "grain", "satoshi", or any Pearl name).
* **Funding:** no treasury, no premine; opt-in **1% pool fee** (`--pool-fee-bps`, default 100, operator-overridable).
