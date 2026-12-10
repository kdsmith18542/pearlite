# Pearlite (`PRLT`)

A **Rust-native, cross-vendor Proof-of-Useful-Work (PoUW) Layer-1 blockchain** built from scratch for consumer GPUs and real AI compute demand.

## Why This Exists

Existing PoUW networks like Pearl (PRL / PearlHash) demonstrated that GPU matrix multiplication can secure a blockchain, but ran into three major bottlenecks:
1. **Hardware Lock-In (v4 / PIP-3):** Moving to strict native FP8 profiles restricts mining to data-center/enterprise hardware (NVIDIA Hopper/Blackwell), cutting out consumer RTX 20/30/40-series and AMD/Intel GPUs.
2. **Unbought Demand:** Synthetic matrix multiplication is "AI-shaped PoW" unless tied to a real buyer marketplace.
3. **ZK & Game-Theory Overhead:** Heavy local Plonky2 proof generation adds a steep "ZK tax" for miners, while tunable noise parameters created jackpot-manipulation exploits.

**This project solves all three** with a unified Rust stack, deterministic `INT8 × INT8 → INT32` cross-vendor GPU compute (`wgpu` / Vulkan), native UTXO compute-job escrow covenants, and lightweight spot-check + optimistic challenge verification.

---

## Architecture & Docs

* [ARCHITECTURE.md](ARCHITECTURE.md) — High-level system design & crate overview
* [docs/ROADMAP.md](docs/ROADMAP.md) — Phased development roadmap (Devnet → Testnet → Mainnet)
* [docs/POUW_PROTOCOL.md](docs/POUW_PROTOCOL.md) — Detailed PoUW math, anti-cheat guarantees, and job escrow lifecycle
* [docs/HARDWARE_COMPATIBILITY.md](docs/HARDWARE_COMPATIBILITY.md) — Cross-vendor GPU support matrix & kernel strategy
* [docs/DEPLOY_VPS.md](docs/DEPLOY_VPS.md) — Hosting the website, explorer and pool on a single VPS (includes the live reference deployment)
* [docs/IMPROVEMENT_PLAN.md](docs/IMPROVEMENT_PLAN.md) — Consensus/tokenomics review with per-item status

---

## Workspace Crates

| Crate | Purpose |
| :--- | :--- |
| `crates/utxo` | UTXO ledger, `Ed25519` signatures, and native `JobEscrow` / `JobClaim` / `JobRefund` / `Challenge` covenants |
| `crates/consensus` | Block headers, deterministic `INT8` matrix generation, $O(N)$ spot-check verification, emission schedule |
| `crates/pouw-miner` | Cross-vendor `wgpu` (Vulkan/Metal/DX12) `INT8` GEMM compute kernel, optional CUDA `dp4a` backend, CPU fallback, and benchmark runner |
| `crates/storage` | Persistent `redb` chain & UTXO store plus a content-addressed BLAKE3 blob store |
| `crates/node` | Full node (`run`), P2P gossip, JSON-RPC, Stratum-PoUW pool (`pool` / `pool-mine`), challenge watcher, devnet runner, and GPU benchmark |
| `crates/wallet` | CLI wallet (`keygen`, `balance`, `send`, `submit-job`, `jobs`, `refund-job`) over node JSON-RPC |

---

## Quickstart

> Requires Rust toolchain (`cargo`) and a Vulkan/Metal/DX12-capable GPU (falls back to CPU automatically if none is detected).

```bash
# Run workspace unit tests (use -j 8 to limit CPU heat)
cargo test -j 8 --workspace

# Benchmark cross-vendor INT8 GEMM on your GPU (and verify bit-exact CPU match)
cargo run -j 8 --release -p node -- bench --dim 256 --iters 10

# Fully re-execute every block's PoUW GEMM and check its output commitment
cargo run -j 8 --release -p node -- verify --data-dir ./data/chain.redb

# Serve the block explorer + JSON-RPC at http://127.0.0.1:9332/
cargo run -j 8 --release -p node -- run --data-dir ./data/chain.redb
# Public/read-only explorer listener (safe behind nginx)
cargo run -j 8 --release -p node -- run --data-dir ./data/chain.redb --public-rpc 127.0.0.1:9334

# Run a local PoUW devnet (mines blocks, creates a JobEscrow, and claims it)
cargo run -j 8 --release -p node -- devnet --blocks 4

# Run a persistent full node with P2P, JSON-RPC, LWMA retargeting, and GPU mining
cargo run -j 8 --release -p node -- run --data-dir ./data/chain.redb --mine
# Light mode: skip per-block full GEMM verification, rely on bonded block challenges
cargo run -j 8 --release -p node -- run --data-dir ./data/chain.redb --mine --light-verify

# Optional CUDA backend (requires the CUDA toolkit; ~2x faster than the portable WGSL kernel)
cargo run -j 8 --release -p node --features cuda -- bench --dim 256 --iters 100

# Stratum-PoUW pool: run a pool node, then a worker miner against it
cargo run -j 8 --release -p node -- pool --listen 127.0.0.1:9340
cargo run -j 8 --release -p node -- pool-mine --pool 127.0.0.1:9340
cargo run -j 8 --release -p node -- pool-payout --min-payout 1000

# Wallet CLI: keygen, balance, send, and submit a deterministic AI compute job
cargo run -j 8 -p wallet -- keygen --out buyer.key
cargo run -j 8 -p wallet -- balance --address <HEX_ADDR>
cargo run -j 8 -p wallet -- send --key ./data/chain.key --to <HEX_ADDR> --amount 1000000
cargo run -j 8 -p wallet -- submit-job --key buyer.key --amount 500000 --dim 32 --layers 2
cargo run -j 8 -p wallet -- jobs
```

---

## License

Dual-licensed under either of:
* [MIT License](LICENSE-MIT)
* [Apache License, Version 2.0](LICENSE-APACHE)

at your option.
