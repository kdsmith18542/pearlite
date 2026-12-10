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
- [x] **Deterministic Quantized Compute Runner:** Multi-layer deterministic `INT8 × INT8 → INT32` compute job execution (`ComputeJobPayload` + `execute_compute_job`) with automatic `PaidJob` mining in `node run --mine` and `wallet submit-job`.
- [x] **Node/P2P Job Payload Registry:** JSON-RPC (`submitjobpayload`, `getjobs`, `getutxos`) and P2P gossip (`NewJobPayload`) for distributing job inputs/weights.
- [ ] **External Model Registry (IPFS / Blob Store):** Content-addressed large model weight streaming beyond inline RPC payloads.
- [ ] **Automated Challenge Watcher:** Background verifier daemon that re-executes `JobClaim`s and broadcasts `ChallengeTx` on mismatch.
- [ ] **Job-Priority Block Weight:** Protocol-defined work-credit bonus for blocks containing verified `PaidJob` claims.

## Phase 3: GPU Kernel Optimization & Pool Ecosystem
- [x] **Tiled / Shared-Memory WGSL Kernel:** 16×16 `var<workgroup>` shared-memory tiling in `gemm_int8.wgsl` (`9.204 GOPS` on Pascal GTX 1080, bit-exact CPU match).
- [ ] **4× `i8` Packing (`extractBits`) + Optional CUDA/ROCm Backends:** Further throughput gains via `cudarc` / ROCm behind feature flags.
- [ ] **Stratum-PoUW Pool Protocol:** Open-source pool server + miner client protocol for smaller consumer-GPU rigs.

## Phase 4: Security Audits, Public Testnet & Fair-Launch Mainnet
- [ ] **Cryptographic & Consensus Audit:** Independent review of UTXO covenant transitions, spot-check soundness, and P2P DoS resistance.
- [ ] **Public Incentivized Testnet:** Multi-vendor GPU stress test (RTX 20/30/40/50, AMD RX 6000/7000/8000, Intel Arc).
- [ ] **Fair-Launch Mainnet Genesis:** 0% premine, 0% VC allocation, 100% mined via PoUW + real AI compute fees.
