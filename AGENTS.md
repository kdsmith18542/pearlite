# AGENTS.md — Pearlite (`PRLT`) Contributor & Agent Guide

## Project Overview
Pearlite (`PRLT`) is a Rust-native, cross-vendor Proof-of-Useful-Work (PoUW) Layer-1 blockchain designed for consumer GPUs and real AI compute demand, avoiding data-center hardware lock-in.

## Build & Thermal Constraints
- **Always pass `-j 8`** to Cargo build/clippy/test commands to avoid excessive CPU heat:
  ```bash
  cargo fmt --all -- --check
  cargo clippy -j 8 --workspace --all-targets -- -D warnings
  cargo test -j 8 --workspace
  ```

## Workspace Crates
- `crates/utxo` — UTXO types, `Ed25519` signatures, and native `JobEscrow` / `JobClaim` / `JobRefund` / `Challenge` covenants.
- `crates/consensus` — Block headers, deterministic `INT8 × INT8 → INT32` matrix generation, $O(N)$ spot-check verification, LWMA difficulty retargeting, and smooth per-block emission.
- `crates/pouw-miner` — Cross-vendor `wgpu` (Vulkan/Metal/DX12) `INT8` GEMM compute kernel (`gemm_int8.wgsl`), CPU fallback, and mining/benchmarking helpers.
- `crates/storage` — Persistent `redb` chain & UTXO storage (`ChainStore`).
- `crates/node` — Full node (`run`), JSON-RPC server, P2P block/tx gossip, local `devnet`, and GPU `bench`.
- `crates/wallet` — CLI wallet (`keygen`, address derivation).

## Invariants & Coding Rules
1. **Bit-Exact Determinism:** Any GPU kernel (`wgpu`/WGSL, CUDA, ROCm) must produce bit-identical `i32` output matching `pouw_miner::gemm_cpu` and `consensus::compute_spot_check_dot`.
2. **No Hardware Lock-In:** Never introduce consensus rules that require vendor-specific floating-point tensor instructions (e.g., Hopper/Blackwell-only FP8).
3. **License:** Dual `MIT OR Apache-2.0`. Preserve license headers and keep dependencies compatible.
4. **CI Parity:** Always ensure `cargo fmt --all -- --check` and `cargo clippy -j 8 --workspace --all-targets -- -D warnings` pass before committing.
