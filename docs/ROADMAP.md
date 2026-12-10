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
- [x] **Job-Priority Block Weight:** `consensus::block_work` gives `PaidJob` blocks a 2× work-credit bonus over `FallbackGemm`, so verified AI compute is preferred under the heaviest-work rule.
- [x] **Full-Computation Verification:** `consensus::verify_pouw_full` recomputes the complete `INT8` GEMM and compares `BLAKE3(C)` to the certificate commitment. It runs on every block commit and reorg by default, and `node verify` re-audits historical chains.
- [x] **Bonded Block-Reward Challenge Game:** Every mined coinbase is locked as `BlockReward` for `CHALLENGE_WINDOW` blocks. Any verifier can publish a `BlockChallenge` tx that consensus accepts only after re-executing the challenged block and confirming its commitment is forged (`consensus::commitment_is_forged`); the bond is then paid to the challenger. `node run --light-verify` disables per-block O(N³) checks and relies on this game, so the mechanism scales to large `POUW_MATRIX_DIM`.

## Phase 3: GPU Kernel Optimization & Pool Ecosystem
- [x] **Tiled / Shared-Memory WGSL Kernel:** 16×16 `var<workgroup>` shared-memory tiling with 4×4 register blocking per thread (64×64 output block) and reusable GPU buffers (`113.544 GOPS` at 256×256, `269.638 GOPS` at 512×512 on Pascal GTX 1080, bit-exact CPU match).
- [x] **4× `i8` Packing (`extractBits`):** Matrices upload as packed `u32` words (4× `i8` each) and are unpacked in-kernel.
- [x] **Optional CUDA Backend:** Feature-gated `cuda` backend (`nvcc` + `__dp4a`) in `crates/pouw-miner/src/gemm_cuda.cu`; `559-576 GOPS` at 512×512 on Pascal GTX 1080, bit-exact CPU match.
- [ ] **Optional ROCm/HIP Backend:** AMD equivalent of the CUDA path behind a feature flag.
- [x] **Stratum-PoUW Pool Protocol:** Pool node (`node pool`, full P2P + JSON-RPC + pool), worker miner (`node pool-mine`), and pro-rata payout (`node pool-payout`) in `crates/node/src/pool.rs`. Shares persist to `<data_dir>.pool.shares.json` across restarts (batched every 5 s); templates include mempool txs and claim their fees.
- [x] **Built-in Explorer & Web UI:** `GET /` serves a self-contained explorer; new RPC surface `getchainstats`, `getblockhash`, `gettransaction`, `getaddresshistory` backed by `tx_location` / `address_history` indexes in `crates/storage`. Deployment guide in `docs/DEPLOY_VPS.md`.

## Phase 3.5: Consensus Hardening & Useful-Work Redesign
Details, rationale and "done when" criteria for every item: [IMPROVEMENT_PLAN.md](IMPROVEMENT_PLAN.md). Must land before the Phase 4 public testnet.

**Landed since the plan was written** (see IMPROVEMENT_PLAN "Status" column):
- Pool share **replay** is fixed: workers randomise `nonce_start` and the pool rejects duplicate `work_hash` (`is_new_share`). Spot-check-only **forgery** is still open.
- `consensus::DECIMALS`/`BASE_UNITS_PER_PRLT` are explicit (6), exposed via RPC, and the explorer formats from them.
- An **emission-sum test** now pins the current curve (10-year band) so T1 can't drift silently.
- Write RPC (`sendrawtx`, `submitjobpayload`, `putblob`) is loopback-only, and `--public-rpc` is a dedicated **read-only** listener so a reverse proxy cannot relay writes.

**P0 — consensus bugs**
- [ ] **Remove `PaidJob` 2× fork-choice weight (DECIDED: keep label, validate it):** chain weight = PoW only; bind all `pouw_cert` fields (incl. `mode`) into `work_seed()` so mined headers can't be relabeled; require exactly one matching `JobClaim` spending `job_txid` with the same `output_hash`.
- [ ] **PQC signatures (ML-DSA-44):** add `PqcHash` lock + `sig_type`, verify with FIPS 204; wallet generates PQC keys; flag height disables Ed25519. Hashes stay BLAKE3.
- [ ] **Proved job challenges:** consensus must re-execute (per-layer Merkle commitments + single-layer fraud proof) instead of accepting any `actual_output_hash != claimed_output_hash`; add miner claim bonds and challenger bonds; require output data availability.
- [ ] **No floating point in consensus:** integer emission and integer LWMA (replace `f64::powf` and the `f64` retarget ratio).
- [ ] **Canonical binary encoding** for headers/txs (replace `serde_json` hashing).
- [ ] **Full 256-bit targets and chain work** (replace top-64-bit approximation).
- [ ] **Timestamp rules:** median-time-past lower bound and future-drift limit.
- [ ] **Longer `CHALLENGE_WINDOW`** (hours to days) for `BlockReward` bonds and job claims.

**P1 — economics & pool**
- [x] **Pool share replay:** reject duplicate submitted headers and randomise the worker nonce start (`crates/node/src/pool.rs`).
- [ ] **Pool share forgery:** fully verify shares (`verify_pouw_full`) or a random sample with bans, not spot checks only.
- [x] **T1–T8 tokenomics DECIDED** (code pending): 1B cap / ~347 PRLT start; 10 PRLT tail; 30k-block ramp; LWMA 60 + timestamp rules; 2 MB / 100 jobs / 1 unit-per-byte fees, fee-rate ordering; 5% job burn after P0.1; `CHALLENGE_WINDOW` 720; 6 decimals; no treasury, opt-in 1% pool fee. Details in IMPROVEMENT_PLAN §P1-Tokenomics.
- [ ] **T1–T8 implement:** raise start reward to ~347 PRLT, add 10 PRLT tail + 30k ramp + 5% burn, LWMA 60, timestamp rules, fee market, 720-block lock, retarget emission test to 1B.

**P2 — useful, GPU-bound work**
- [ ] **INT8 Komargodski–Weinstein PoUW (research vision only — never "cuPOW")** ([arXiv:2504.09971](https://arxiv.org/abs/2504.09971)): seeded low-rank noise, lottery from our **forge transcript ticket** (Pearlite-native name for the transcript lottery), consensus-fixed 1k–4k shapes, buyer GEMM tiles *are* the mining work; INT8 noise security analysis first.
- [ ] **Integer-only inference spec** (fixed-point nonlinearities) before accepting non-GEMM paid jobs.
- [ ] **GTX 1080 floor card:** consensus requires only `INT8 × INT8 → INT32`; every PoW parameter change publishes GTX 1080 Vulkan + CUDA benchmarks.
- [ ] **Two-tier VRAM rule:** mining working set ≤ 512 MB by consensus (with a test), so 4–6 GB cards stay eligible; paid jobs declare `min_vram_mb` in `JobEscrow` and miners only take jobs that fit (6 GB default policy leaves ~2 GB headroom on 8 GB cards).
- [ ] **Hashrate unit (1 H = one INT8 MAC):** per-GPU H/s in miner console and `node bench`, `getnetworkhashps` from difficulty, pool reported vs effective hashrate, temps/power/H-per-watt where available; document the unit in HARDWARE_COMPATIBILITY.md.
- [ ] **Pascal `dp4a` kernel optimization:** ~559 GOPS today vs ~35 TOPS theoretical on GTX 1080; also try WGSL `dot4I8Packed` if `wgpu` exposes it.
- [ ] **Pascal driver/toolkit pinning:** document NVIDIA R580 legacy driver (last branch with Pascal) and a CUDA toolkit that still targets `sm_61`.
- [ ] **Cross-vendor tensor path:** evaluate Vulkan cooperative matrix; ROCm/HIP and Intel backends alongside CUDA.

**P3 — docs & positioning**
- [ ] **Correct PIP-3 claims:** draft status, certificate-version wording, disputed GPU list; cite sources; source or soften "Plonky2 ZK tax" and "`noise_rank` exploit" claims.
- [ ] **Hardware table honesty:** "Expected" until benchmarked on real cards.
- [ ] **Wording:** "GPU PoW + verifiable INT8 compute marketplace" until the P2 redesign lands; check `PRLT` vs `PRL` name/trademark risk.

## Phase 3.6: Hosted Pool & Explorer (done)
- [x] **Single-VPS deployment:** `pearlite-pool.service` on an a small VPS serving P2P `9333`, pool `9340`, public read-only RPC `9334` behind nginx, and the built-in explorer at `/`.
- [x] **Operational hardening:** ufw (22/80/443/9333/9340), systemd restart policy, loopback-only write RPC, read-only public listener.
- [x] **End-to-end proof:** a GTX 1080 worker mined 62 shares into the hosted pool, producing 15 blocks; runbook in [DEPLOY_VPS.md](DEPLOY_VPS.md).
- [ ] **TLS + domain:** planned domain **example.org** (availability checked, order pending); certbot once pointed at the host, then link the explorer from the README.

## Phase 4: Security Audits, Public Testnet & Fair-Launch Mainnet

**Entry criteria** (all must hold before opening the testnet):
- [ ] Every Phase 3.5 **P0** item closed, with a regression test per exploit.
- [ ] **P1** closed, or each remaining item accepted in writing with rationale.
- [ ] Genesis parameters frozen: supply, emission schedule, decimals, `CHALLENGE_WINDOW`, block time, `POUW_MATRIX_DIM`.
- [ ] `node verify` passes on the full chain; reorg, restart and pool-restart drills documented.
- [ ] Audit scope agreed and scheduled (code freeze date set).

- [ ] **Cryptographic & Consensus Audit:** Independent review of UTXO covenant transitions, spot-check soundness, and P2P DoS resistance.
- [ ] **Public Incentivized Testnet:** Multi-vendor GPU stress test (GTX 10-series Pascal, RTX 20/30/40/50, AMD RX 6000/7000/8000, Intel Arc).
- [ ] **Fair-Launch Mainnet Genesis:** 0% premine, 0% VC allocation, 100% mined via PoUW + real AI compute fees.
