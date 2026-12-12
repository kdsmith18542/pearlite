# Pearlite (`PRLT`) Protocol and Architecture (Draft)

Pearlite is a Rust Layer-1 Proof-of-Useful-Work (PoUW) blockchain for
**cross-vendor consumer GPUs** and **paid AI compute**. Consensus uses only
`INT8 × INT8 → INT32` integer arithmetic, so it never depends on data-center-only
instructions such as the FP8 path in Pearl's draft PIP-3 proposal
([references](docs/REFERENCES.md)).

---

## 1. Design Comparison with Pearl

| Area | Pearl's design | Pearlite |
| :--- | :--- | :--- |
| **Hardware** | Pearl's draft FP8 path (PIP-3) targets recent data-center-class GPUs; which consumer cards it would exclude is disputed. | **Cross-vendor baseline** through `wgpu` (Vulkan, Metal, DX12) using deterministic `INT8` arithmetic. NVIDIA is measured; AMD, Intel and Apple run the same kernel and are not yet benchmarked. Optional CUDA backend. |
| **Useful work** | Pearl's noised GEMM lottery over synthetic matrices; no native buyer marketplace. | Miners take **paid compute jobs** (`JobEscrow` outputs) when available and fall back to a deterministic `INT8` GEMM otherwise. |
| **Verification** | Pearl uses Plonky2 certificates; Pearlite has not benchmarked their cost. | **Full re-execution:** every node recomputes the 64×64 block GEMM (about 262k MACs) and every job claim. Spot checks and bonded challenges are extra checks, not substitutes. |
| **Difficulty** | Pearl's noise parameters are being revised. | Work per attempt is fixed by `POUW_MATRIX_DIM`; difficulty is a plain `work_hash <= target` check with no tunable multipliers. |
| **Codebase** | Multi-language stack. | **Single Rust workspace** for node, consensus, UTXO state, wallet and GPU miner. |

---

## 2. Workspace Structure
```text
pearlite/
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
or protocol labels, and it deliberately diverges from Pearl's draft PIP-3 by
staying cross-vendor `INT8` instead of Hopper/Blackwell-only FP8 (AGENTS.md #2).

| Pearl's name (cite and qualify) | Pearlite's name (use in code and docs) |
| :--- | :--- |
| Pearl's `cuPOW` / Pearl's `NoisyGEMM` | `FallbackGemm` / `PaidJob` GEMM (`gemm_int8`, `verify_pouw_full`) |
| Pearl's Jackpot policy/checks | Sensitivity rule + `BlockChallenge` / `Challenge` game |
| Pearl's `grain` (1e-8 PRL) | **nacre** (1e-6 `PRLT`): 1 PRLT = 1,000,000 nacre |
| Pearl's `prl1p` / Taproot+P2MR address | `BLAKE3(pubkey)` address + `PqcHash` ML-DSA-44 lock (FIPS 204) |
| Pearl's `pearld`, Pearl's `oyster`, cert versions | `node`, `wallet`, `PouwCertificate` + `pouw_meta`-style binding |
| FP8-only mining (PIP-3 draft) | **Not ported by design**: consensus requires only `INT8×INT8→INT32` |
| pool protocol (generic Stratum) | **Stratum-PRLT** (`pool` / `pool-mine` / `pool-payout`; a share is a fully re-executed `PouwCertificate` under the pool's share target, 4 times easier than the network target; a share that also meets the network target is submitted as a block) |
| hashrate unit | **PRLT H/s**: 1 H = 1 INT8 MAC (`N³` per attempt); never quote in Pearl's H/s |

Rule: if a Pearl term must appear (e.g. comparing designs or citing a result),
always write "Pearl's X" with the source link. New Pearlite concepts get
Pearlite-native names.

---

## 3. Ledger: UTXO with Native Compute-Job Covenants

Rather than adding a full EVM or smart-contract VM, the ledger uses a **UTXO model** with native transaction types. `Coinbase` pays the block subsidy and fees into `BlockReward` outputs; the others are:

1. **`Transfer`**: Standard UTXO spend. Consensus uses **ML-DSA-44 (FIPS 204)** via `PqcHash` locks and `TxInput.sig_type`; Ed25519 is legacy-only and sunset at height 1: Ed25519 inputs are rejected and no new `PubKeyHash` output can be created. Addresses stay `BLAKE3(pubkey)` (32 B).
2. **`JobEscrow`**: Buyer locks `amount` tokens for a compute job:
   * `model_hash` (`[u8; 32]`): Content hash of the quantized model / weights.
   * `input_hash` (`[u8; 32]`): Hash of the prompt / input tensor batch.
   * `work_units` (`u64`): Estimated deterministic MACs/ops required.
   * `expiry_height` (`u64`): Block height after which the buyer can reclaim funds if unfulfilled.
   * `buyer_pubkey_hash` (`[u8; 32]`): Refund recipient.
   * `min_vram_mb` (`u64`): Worker VRAM budget the buyer requires (default 6 GB).
3. **`JobClaim`**: Miner references an unspent `JobEscrow` UTXO and commits `output_hash`, `layer_roots` (one BLAKE3 root per layer), and the bounded `ComputeJobPayload` itself. The chain re-executes the payload and checks every root; because the data is in the transaction, validity never depends on a node-local blob store. The escrowed amount becomes a `ChallengeLocked` miner bond for exactly `CHALLENGE_WINDOW`, minus the 5% burn.
4. **`JobRefund`**: Buyer reclaims an unfulfilled `JobEscrow` UTXO once `chain_height > expiry_height`.
5. **`BlockChallenge { block_height }`**: Spends a `BlockReward` bond. Consensus accepts it only after re-executing the challenged block and proving its output commitment is forged; the bond then goes to the challenger.
6. **`Challenge { layer, actual_output_hash }`**: A verifier names one layer, adds a `MIN_CHALLENGE_BOND`, and consensus accepts the challenge only after re-executing the payload and proving the committed layer root is wrong. A random/differing hash is not proof; an invalid challenge is rejected. The challenger receives the claim plus the bond.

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
  * `output_commitment` (`[u8; 32]`): BLAKE3 hash of the full `i32` output matrix.
  * `spot_checks`: exactly 8 `(row, col, value)` entries at indices derived by Fiat-Shamir from `BLAKE3(work_seed || output_commitment)`; each is checkable in $O(N)$.
  * `work_hash` (`[u8; 32]`): `BLAKE3(work_seed || output_commitment)`, which must satisfy `work_hash <= difficulty_target`.

### 4.2 Chain Weight and Validation
* Chain weight is **PoW-only**: `block_work` has no `mode` branch.
* The block subsidy must be placed in `BlockReward` outputs with `unlock_height = height + CHALLENGE_WINDOW`; a spendable coinbase lock is rejected, so the block-challenge bond cannot be skipped.
* `commit_block`/reorg are serialized in-process; duplicate inputs, same-block double spends, and fabricated genesis reorgs are rejected.
* Paid-job payloads are bounded by `MAX_JOB_DIM = 64` and `MAX_JOB_LAYERS = 16` before any CPU re-execution.
* `PaidJob` is a validated label: the header must contain exactly one `JobClaim` spending the named `job_txid` with the same `output_hash`, and the label is part of `work_seed` so a mined header cannot be relabelled.
* Every production node re-executes every block commitment and every job claim. The bonded `BlockChallenge` / `Challenge` games remain as defense-in-depth and are proved by re-execution before a slash is applied.
* Headers, transactions, and signing views use versioned canonical binary encodings (`PRLT-HEADER-V2`, `PRLT-TX-V1`, `PRLT-SIGN-V3`), not JSON hashing. The signing view commits to every spent output (amount and lock), so a wallet misled about what it spends produces an invalid transaction instead of overpaying the fee. It also commits to the chain id (the genesis block hash), so a signature made for one network is invalid on every other, even when a reused key spends an outpoint that exists on both.

### 4.3 Why `INT8 × INT8 → INT32`?
* **Bit-Exact Cross-Vendor Determinism:** Integer accumulation (`i8 * i8 -> i32`) produces identical results across NVIDIA, AMD, Intel, and CPU verifiers, avoiding floating-point rounding drift that forces hardware whitelists.
* **AI-Aligned:** Modern quantized LLM inference (GGUF/GPTQ/AWQ `INT8`) relies heavily on `INT8` matrix multiplication.

---

### 4.4 Networking and Pool Payouts
* Peers exchange newline-delimited JSON. A peer must send `Hello` within 10 s, and peers ping with `Hello` every 60 s; a peer silent for 5 minutes or not reading for 30 s is dropped.
* Of 64 peer slots, 48 accept inbound connections, at most 4 per address, so a node can always dial its configured peers. Configured peers are re-dialed after a disconnect.
* Sync uses block locators. Replies are capped at 2,000 blocks and 8 MiB. A competing fork is buffered only after each block passes full work at the difficulty the chain rule requires, then applied as one reorg if it has more total work.
* The Stratum-PRLT pool pushes a new work template to every worker within 2 s of any tip change (its own block, a peer's block or a reorg), and the worker switches to it at once, so nobody hashes stale work. A quiet connection gets a `Ping` every 60 s, answered with `Pong`, which keeps it and any NAT mapping alive; writes time out after 30 s and a worker silent for 15 min is dropped.
* The Stratum-PRLT pool records each found block with the shares that earned it. `pool-payout` pays each block's reward to its own shares once the 720-block lock ends, keeps credits below the minimum as change, and records every payout before sending it so a halted run can never pay twice.
* The Stratum-PRLT pool claims open paid jobs like a solo miner: it runs the job on the CPU reference, puts its signed `JobClaim` in the work template and tells workers to mine in `PaidJob` mode. The claim bond is locked to the pool address and paid to the block's shares once it unlocks.

## 5. Tokenomics
* **Target Block Time:** `60s`, fixed by consensus (`TARGET_BLOCK_TIME_SECS`).
* **Difficulty Retarget:** LWMA over `60` blocks applied to the window's average target (never the last block's, which compounds corrections), full 256-bit targets, a median-time-past lower bound, monotonic timestamps (never older than the parent), and a two-block-time future-drift limit, which bounds how much future time a miner can bank into one difficulty easing step.
* **Emission Curve:** Smooth per-block decay (no abrupt halving cliffs), with **0% premine**: 100% distributed via PoUW block rewards + `JobEscrow` fees. **30,000-block linear ramp** at launch, unpaid amount not minted.
* **Max Supply:** `1,000,000,000` target for the decaying curve. Start at **347 PRLT/block**, halve smoothly every 2,000,000 blocks (integer fixed-point), plus a **10 PRLT/block permanent tail** (~0.5%/yr, intentionally uncapped). The decay-curve sum is pinned by `test_emission_schedule_is_integer_and_hits_1b`.
* **Job Fees:** 95% to miner, **5% burned** in `JobClaim` (enforced in the UTXO layer).
* **Fee Market:** 2 MB max canonical block, 10,000 txs/block, 100 job txs/block (including `BlockChallenge`), 1 nacre/byte minimum relay (fraud proofs exempt), fee-rate ordering, mempool count/byte caps with eviction and post-block revalidation.
* **Challenge Window:** `720` blocks / 12 h for block rewards and job claims; pools pay only matured outputs.
* **Decimals:** `6` (`consensus::DECIMALS`), i.e. 1 PRLT = 1,000,000 **nacre** (the minor unit; never "grain", "satoshi", or any Pearl name).
* **Funding:** no treasury, no premine; opt-in **1% pool fee** (`--pool-fee-bps`, default 100, operator-overridable).
