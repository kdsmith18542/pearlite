# Pearlite (`PRLT`) — Development Roadmap

## Phase 0: Core Prototype (Current)
- [x] Workspace architecture (`utxo`, `consensus`, `pouw-miner`, `node`, `wallet`)
- [x] UTXO model with native `JobEscrow`, `JobClaim`, `JobRefund`, and `Challenge` covenants
- [x] Deterministic `INT8 × INT8 → INT32` matrix PoUW + $O(N)$ Fiat-Shamir spot-check verification
- [x] Cross-vendor `wgpu` (Vulkan/Metal/DX12) compute shader with bit-exact CPU fallback
- [x] Local single-node devnet & GPU benchmark CLI

## Phase 1: Persistent Node, P2P & Difficulty Retargeting
- [ ] **Persistent Storage:** Replace in-memory `UtxoSet` with `sled` or `rocksdb` block/UTXO/header store + chain reorg handling (longest-chain / heaviest-work rule).
- [ ] **P2P Networking:** `libp2p` gossipsub for block headers, transactions, and `JobEscrow` mempool propagation.
- [ ] **LWMA Difficulty Retargeting:** Per-block / 10-block Linearly Weighted Moving Average difficulty adjustment targeting `60s` block intervals.
- [ ] **JSON-RPC / HTTP API:** Standard node RPC for wallet balance queries, raw transaction submission, and block explorer indexing.

## Phase 2: Real AI Inference Pipeline & Fraud Proofs
- [ ] **Off-Chain Payload Registry:** Content-addressed model/input fetching (IPFS / HTTP / peer-to-peer blob transfer) keyed by `model_hash` and `input_hash`.
- [ ] **Deterministic Quantized Inference Runner:** Integrate a deterministic `INT8` LLM/embedding inference kernel (e.g., `candle` or custom `wgpu` quantized matmul) so `JobClaim` proofs bind to real model outputs.
- [ ] **Challenge Execution:** Complete `ChallengeTx` verification logic so verifiers can deterministically re-execute disputed `JobClaim` outputs and slash invalid miners within `CHALLENGE_WINDOW`.
- [ ] **Job-Priority Block Weight:** Give blocks containing verified `PaidJob` claims a protocol-defined work-credit bonus so miners always prefer paid buyer jobs over `FallbackGemm`.

## Phase 3: GPU Kernel Optimization & Pool Ecosystem
- [ ] **Tiled / Shared-Memory WGSL Kernel:** Optimize `gemm_int8.wgsl` with `var<workgroup>` shared memory tiling + 4x `i8` packing (`extractBits`) for 5–10x speedup on consumer GPUs.
- [ ] **Optional Vendor Backends:** Add `cudarc` (NVIDIA CUDA) and ROCm backends behind Cargo feature flags, while keeping `wgpu` as the universal zero-setup baseline.
- [ ] **Stratum-PoUW Pool Protocol:** Open-source pool server + miner client protocol so smaller consumer-GPU rigs can pool hashrate and share `JobEscrow` + block rewards.

## Phase 4: Security Audits, Public Testnet & Fair-Launch Mainnet
- [ ] **Cryptographic & Consensus Audit:** Independent review of UTXO covenant transitions, spot-check soundness, and P2P DoS resistance.
- [ ] **Public Incentivized Testnet:** Multi-vendor GPU stress test (RTX 20/30/40/50, AMD RX 6000/7000/8000, Intel Arc).
- [ ] **Fair-Launch Mainnet Genesis:** 0% premine, 0% VC allocation, 100% mined via PoUW + real AI compute fees.
