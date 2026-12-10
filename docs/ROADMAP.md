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

## Phase 4: Security Audits, Public Testnet & Fair-Launch Mainnet- [ ] **Cryptographic & Consensus Audit:** Independent review of UTXO covenant transitions, spot-check soundness, and P2P DoS resistance.
- [ ] **Public Incentivized Testnet:** Multi-vendor GPU stress test (RTX 20/30/40/50, AMD RX 6000/7000/8000, Intel Arc).
- [ ] **Fair-Launch Mainnet Genesis:** 0% premine, 0% VC allocation, 100% mined via PoUW + real AI compute fees.
