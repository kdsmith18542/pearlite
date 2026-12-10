# Pearlite (`PRLT`) — Development Roadmap

## Phase 0: Core Prototype (Current)
- [x] Workspace architecture (`utxo`, `consensus`, `pouw-miner`, `node`, `wallet`)
- [x] UTXO model with native `JobEscrow`, `JobClaim`, `JobRefund`, and `Challenge` covenants
- [x] Deterministic `INT8 × INT8 → INT32` matrix PoUW + $O(N)$ Fiat-Shamir spot-check verification
- [x] Cross-vendor `wgpu` (Vulkan/Metal/DX12) compute shader with bit-exact CPU fallback
- [x] Local single-node devnet & GPU benchmark CLI

## Phase 1: Persistent Node, P2P & Difficulty Retargeting
- [x] **Persistent Storage:** `redb` block/UTXO/header store (`crates/storage`) + chain reorg handling (heaviest-work rule).
- [x] **P2P Networking:** Async TCP gossip (`crates/node/src/p2p.rs`) for block headers, block sync, new blocks, and `JobEscrow` mempool propagation.
- [x] **LWMA Difficulty Retargeting:** 10-block Linearly Weighted Moving Average difficulty adjustment targeting `60s` block intervals.
- [x] **JSON-RPC / HTTP API:** Node RPC (`getinfo`, `getblock`, `getbalance`, `getmempool`, `sendrawtx`) in `crates/node/src/rpc.rs`.

## Phase 2: Real AI Inference Pipeline & Fraud Proofs
- [x] **Consensus-Fixed Work Dimension:** `POUW_MATRIX_DIM = 64` enforced on every block certificate, preventing miner-chosen trivial dimensions.
- [x] **Deterministic Quantized Compute Runner:** Multi-layer deterministic `INT8 × INT8 → INT32` compute job execution (`ComputeJobPayload` + `execute_compute_job`) with automatic `PaidJob` mining in `node run --mine` and `wallet submit-job`.
- [x] **Node/P2P Job Payload Registry:** JSON-RPC (`submitjobpayload`, `getjobs`, `getutxos`) and P2P gossip (`NewJobPayload`) for distributing job inputs/weights.
- [x] **External Model Registry (IPFS / Blob Store):** Content-addressed `BlobStore` (`crates/storage/src/blobs.rs`, BLAKE3-keyed) with `putblob` / `getblob` JSON-RPC streaming for large model weights and job inputs.
- [x] **Automated Challenge Watcher:** Background verifier daemon (`crates/node/src/watcher.rs`) that re-executes `JobClaim`s and broadcasts `ChallengeTx` on mismatch.
- [x] **PoW-Only Chain Weight:** `consensus::block_work` ignores `mode`; `PaidJob` is a validated label bound into `work_seed` and must contain a matching `JobClaim`.
- [x] **Full-Computation Verification:** `consensus::verify_pouw_full` recomputes the complete `INT8` GEMM and compares `BLAKE3(C)` to the certificate commitment. It runs on every block commit and reorg by default, and `node verify` re-audits historical chains.
- [x] **Bonded Block-Reward Challenge Game:** Every mined coinbase is locked as `BlockReward` for `CHALLENGE_WINDOW` blocks. Any verifier can publish a `BlockChallenge` tx that consensus accepts only after re-executing the challenged block and confirming its commitment is forged (`consensus::commitment_is_forged`); the bond is then paid to the challenger. Every production node runs full per-block O(N³) verification; the challenge game is defense-in-depth. There is no production light mode (removed to prevent split-brain consensus).

## Phase 3: GPU Kernel Optimization & Pool Ecosystem
- [x] **Tiled / Shared-Memory WGSL Kernel:** 16×16 `var<workgroup>` shared-memory tiling with 4×4 register blocking per thread (64×64 output block) and reusable GPU buffers (`113.544 GOPS` at 256×256, `269.638 GOPS` at 512×512 on Pascal GTX 1080, bit-exact CPU match).
- [x] **4× `i8` Packing (`extractBits`):** Matrices upload as packed `u32` words (4× `i8` each) and are unpacked in-kernel.
- [x] **Optional CUDA Backend:** Feature-gated `cuda` backend (`nvcc` + `__dp4a`) in `crates/pouw-miner/src/gemm_cuda.cu`; `559-576 GOPS` at 512×512 on Pascal GTX 1080, bit-exact CPU match.
- [ ] **Optional ROCm/HIP Backend:** AMD equivalent of the CUDA path behind a feature flag. **Deferred by maintainer decision 2026-12-10** (no AMD hardware to compile/verify).
- [x] **Stratum-PRLT Pool Protocol:** Pool node (`node pool`, full P2P + JSON-RPC + pool), worker miner (`node pool-mine`), and pro-rata payout (`node pool-payout`) in `crates/node/src/pool.rs`. Shares persist to `<data_dir>.pool.shares.json` across restarts (batched every 5 s); templates include mempool txs and claim their fees.
- [x] **Built-in Explorer & Web UI:** `GET /` serves a self-contained explorer; new RPC surface `getchainstats`, `getblockhash`, `gettransaction`, `getaddresshistory` backed by `tx_location` / `address_history` indexes in `crates/storage`. Deployment guide in `docs/DEPLOY_VPS.md`.

## Phase 3.5: Consensus Hardening & Useful-Work Redesign
Details, rationale and "done when" criteria for every item: [IMPROVEMENT_PLAN.md](IMPROVEMENT_PLAN.md). Must land before the Phase 4 public testnet.

**Landed since the plan was written** (see IMPROVEMENT_PLAN "Status" column):
- Pool share **replay** is fixed: workers randomise `nonce_start` and the pool rejects duplicate `work_hash` (`is_new_share`).
- Pool share **forgery** is fixed: shares are fully re-executed (`verify_share` → `verify_pouw_full_work`), not spot-check-only.
- **ML-DSA-44 signatures** are live: `PqcHash` locks, `sig_type`, ML-DSA key files, and Ed25519 sunset at height 1.
- **Integer emission + LWMA 60 + full 256-bit targets** are implemented; consensus has no `f32`/`f64`.
- **Canonical binary encoding** covers `txid`, `signing_digest`, `block_hash`, and `work_seed`; `mode`/`matrix_dim` are bound into the work seed.
- **Timestamp rules** (median-time-past + 2 h future drift) and the **720-block challenge window** are enforced in `commit_block` and reorg.
- **Job claims are proved**: the chain re-executes the on-chain payload, checks every layer root, and only accepts a challenge after a proven mismatch; challenger bond required.
- **Fee market / DoS limits**: 2 MB block cap, 100 job txs, 1 nacre/byte relay floor, fee-rate ordering, mempool count/byte caps with eviction, per-peer throttle.
- **`Cargo.lock` is tracked** and CI builds/tests with `--locked`.
- `consensus::DECIMALS`/`BASE_UNITS_PER_PRLT` are explicit (6), exposed via RPC, and the explorer formats from them.
- An **emission-sum test** now pins the current curve (10-year band) so T1 can't drift silently.
- Write RPC (`sendrawtx`, `submitjobpayload`, `putblob`) is loopback-only, and `--public-rpc` is a dedicated **read-only** listener so a reverse proxy cannot relay writes.

**P0 — consensus bugs**
- [x] **`PaidJob` weight removed (label kept + validated):** chain weight = PoW only; `mode`/`matrix_dim` bound into `work_seed()`; a `PaidJob` header must contain exactly one matching `JobClaim` spending `job_txid` with the same `output_hash`. Regression: `test_paid_job_relabel_is_rejected_at_commit`.
- [x] **PQC signatures (ML-DSA-44):** `PqcHash` lock + `sig_type`, FIPS 204 verification, ML-DSA key files/wallet, Ed25519 sunset at height 1. Hashes stay BLAKE3. Tests: invalid ML-DSA and legacy Ed25519 spends rejected.
- [x] **Proved job challenges:** `JobClaim` commits per-layer roots; the chain re-executes the on-chain payload and checks every root; a `Challenge` is accepted only after a proven layer mismatch. The claim is the miner bond and the challenger must add `MIN_CHALLENGE_BOND`; the payload travels inside the claim, so verification never depends on a local blob store. Production nodes reject forged claims at commit; the watcher challenge path remains as defense-in-depth and is exercised in tests.
- [x] **No floating point in consensus:** fixed-point integer emission (347 start, 30k ramp, 10 PRLT tail) and integer LWMA 60 with `U256`/`U512`. `grep -rn "f32\|f64" crates/consensus crates/utxo crates/storage` is empty.
- [x] **Canonical binary encoding** for headers/txs (`PRLT-HEADER-V1`, `PRLT-TX-V1`, `PRLT-SIGN-V1`); `serde_json` remains only as a storage/transport format, never for hashing.
- [x] **Full 256-bit targets and chain work** (`U256` work, `U512` retarget; low bytes participate in the LWMA test).
- [x] **Timestamp rules:** 11-header median-time-past lower bound and +2 h future-drift limit in `commit_block` and reorg.
- [x] **`CHALLENGE_WINDOW = 720`** (12 h at 60 s) for `BlockReward` bonds and job claims; the subsidy must sit in exact-window `BlockReward` outputs; pool payouts spend only matured outputs.

**P1 — economics & pool**
- [x] **Pool share replay:** reject duplicate submitted headers and randomise the worker nonce start (`crates/node/src/pool.rs`).
- [x] **Pool share forgery:** every share is fully re-executed (`verify_share` → `verify_pouw_full_work`). Regression: `test_forged_share_is_rejected_by_full_verification`.
- [x] **T1–T8 tokenomics DONE:** 1B cap / ~347 PRLT start; 10 PRLT tail; 30k-block ramp; LWMA 60 + timestamp rules; 2 MB / 100 jobs / 1 unit-per-byte fees, fee-rate ordering; 5% job burn after P0.1; `CHALLENGE_WINDOW` 720; 6 decimals; no treasury, opt-in 1% pool fee. Details in IMPROVEMENT_PLAN §P1-Tokenomics.
- [x] **T1–T8 implement:** 347 PRLT start, 10 PRLT tail, 30k ramp, 5% job burn, LWMA 60, timestamp rules, 2 MB/10k-tx/100-job caps, 1 nacre/byte relay floor + fee-rate ordering, 720-block lock, integer emission test to the 1B band. Pool fee defaults to 1% (`--pool-fee-bps`).

**P2 — useful, GPU-bound work**
- [ ] **INT8 Komargodski–Weinstein PoUW (research vision only — never "cuPOW")** ([arXiv:2504.09971](https://arxiv.org/abs/2504.09971)): deterministic forge-ticket prototype in `consensus::forge` (seed/noise/transcript/ticket + tests); **not activated** until the INT8 noise security analysis and consensus activation plan are complete.
- [x] **Integer-only inference spec:** [INFERENCE_SPEC.md](INFERENCE_SPEC.md) defines `i8`/`i32` arithmetic, requantisation, allowed nonlinearities, and the GEMM-only gate.
- [x] **GTX 1080 floor card:** consensus requires only `INT8 × INT8 → INT32`; measured Vulkan/CUDA numbers and the benchmark-honesty rule are in [HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md).
- [x] **Two-tier VRAM rule:** `MAX_MINING_WORKING_SET_BYTES = 512 MB` with a test; `JobEscrow.min_vram_mb` + `node run --vram-mb` (6 GB default) make miners skip jobs that do not fit.
- [x] **Hashrate unit (1 H = one INT8 MAC):** `node bench` prints PRLT H/s, `getnetworkhashps` derives it from the tip target, and [HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md) defines the unit.
- [x] **Pascal `dp4a` / WGSL tuning:** measured **644.7 GOPS** CUDA (`__dp4a`, 512×512) and **286.3 GOPS** WGSL after raising `KTILE` to 32 (bit-exact); `dot4I8Packed` is absent from wgpu/naga 22. Further tuning toward the ~35 TOPS peak is optional backlog.
- [x] **Pascal driver/toolkit pinning:** R580 legacy + `sm_61` toolkit guidance recorded in [HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md).
- [ ] **Cross-vendor tensor path:** evaluated in [HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md); optional only if bit-exact. **Deferred by maintainer decision 2026-12-10** with ROCm/HIP/Intel hardware unavailable.

**P3 — docs & positioning**
- [x] **Correct PIP-3 claims:** draft status, certificate-version wording, and the disputed GPU list are qualified/cited; unsourced "ZK tax" and "`noise_rank` exploit" claims are softened in IMPROVEMENT_PLAN §P3.
- [x] **Hardware table honesty:** measured vs expected is explicit in [HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md); unmeasured rows stay "Expected".
- [x] **Wording:** "GPU PoW + verifiable INT8 compute marketplace" is the current positioning; `PRLT` vs `PRL` remains a pre-launch trademark check.

## Phase 3.6: Hosted Pool & Explorer (done)
- [x] **Single-VPS deployment:** `pearlite-pool.service` on an a small VPS serving P2P `9333`, pool `9340`, public read-only RPC `9334` behind nginx, and the built-in explorer at `/`.
- [x] **Operational hardening:** ufw (22/80/443/9333/9340), systemd restart policy, loopback-only write RPC, read-only public listener.
- [x] **End-to-end proof:** a GTX 1080 worker mined 66 shares into the hosted pool, producing 19 blocks; `node verify` re-executed 19/19; runbook in [DEPLOY_VPS.md](DEPLOY_VPS.md).
- [ ] **TLS + domain:** planned domain **example.org** (availability checked, order pending); certbot once pointed at the host, then link the explorer from the README.

## Phase 4: Security Audits, Public Testnet & Fair-Launch Mainnet

**Entry criteria** (all must hold before opening the testnet; full scope in [AUDIT_SCOPE.md](AUDIT_SCOPE.md), drills in [DRILLS.md](DRILLS.md)):
- [x] Every Phase 3.5 **P0** item closed, with a regression test per exploit.
- [x] **P1** closed (pool forgery, mempool/P2P limits, `Cargo.lock`/`--locked`, T1–T8).
- [ ] Genesis parameters frozen: candidate values and the freeze checklist are in [GENESIS.md](GENESIS.md); set the launch timestamp and publish the final hash.
- [x] `node verify` passes on the live chain (19/19 blocks re-executed); reorg/restart/pool-restart drills documented in [DRILLS.md](DRILLS.md). Repeat on the frozen genesis candidate before launch.
- [ ] Audit scope agreed and scheduled (code freeze date set).

- [ ] **Cryptographic & Consensus Audit:** Independent review of UTXO covenant transitions, spot-check soundness, and P2P DoS resistance. Release packaging is ready in [RELEASE.md](RELEASE.md).
- [ ] **Public Incentivized Testnet:** testnet genesis/config prepared and locally verified (18/18 blocks) in [TESTNET.md](TESTNET.md); public multi-vendor GPU stress test (GTX 10-series Pascal, RTX 20/30/40/50, AMD RX 6000/7000/8000, Intel Arc) still needs external hardware.
- [ ] **Fair-Launch Mainnet Genesis:** 0% premine, 0% VC allocation, 100% mined via PoUW + real AI compute fees.
