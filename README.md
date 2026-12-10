# Pearlite (`PRLT`)

A **Rust-native, cross-vendor Proof-of-Useful-Work (PoUW) Layer-1 blockchain** built from scratch for consumer GPUs and real AI compute demand.

## Why This Exists

Existing PoUW networks like Pearl (PRL) demonstrated that GPU matrix multiplication can secure a blockchain. Pearlite takes the *idea* — a matrix-multiplication lottery with noise — and deliberately diverges where it matters for consumer hardware:

1. **No hardware lock-in:** consensus requires only `INT8 × INT8 → INT32`. Pearl's draft FP8 path (PIP-3) would restrict mining to Hopper/Blackwell-class cards; Pearlite keeps Pascal/RTX/AMD/Intel-class hardware eligible. FP8-only rules are not ported (AGENTS.md #2).
2. **Real buyer demand, not just "AI-shaped PoW":** native `JobEscrow` / `JobClaim` covenants let buyers pay for deterministic compute. Until buyer tiles *are* the lottery (P2), the honest label is **"GPU PoW + verifiable INT8 compute marketplace"**.
3. **Lightweight verification:** O(N) spot checks for fast paths, full re-execution at the fixed 64×64 consensus dimension, and bonded challenge games for light nodes. Pearlite does not repeat unverified claims about a competitor's "ZK tax" or noise exploit; those were removed from the positioning.

The stack is a unified Rust workspace: deterministic `INT8 × INT8 → INT32` cross-vendor GPU compute (`wgpu` / Vulkan / Metal / DX12), ML-DSA-44 post-quantum signatures, native UTXO covenants, canonical binary hashing, and integer-only consensus.

---

## Architecture & Docs

* [ARCHITECTURE.md](ARCHITECTURE.md) — High-level system design & crate overview
* [docs/ROADMAP.md](docs/ROADMAP.md) — Phased development roadmap (Devnet → Testnet → Mainnet)
* [docs/POUW_PROTOCOL.md](docs/POUW_PROTOCOL.md) — Detailed PoUW math, anti-cheat guarantees, and job escrow lifecycle
* [docs/HARDWARE_COMPATIBILITY.md](docs/HARDWARE_COMPATIBILITY.md) — Cross-vendor GPU support matrix, measured vs expected, PRLT H/s unit
* [docs/INFERENCE_SPEC.md](docs/INFERENCE_SPEC.md) — Integer-only paid-job arithmetic and the non-GEMM gate
* [docs/FORGE_TICKET.md](docs/FORGE_TICKET.md) — P2 forge-transcript-ticket research design (not consensus yet)
* [docs/AUDIT_SCOPE.md](docs/AUDIT_SCOPE.md) — Phase 4 audit/testnet entry criteria
* [docs/GENESIS.md](docs/GENESIS.md) — Candidate genesis parameters and freeze checklist
* [docs/RELEASE.md](docs/RELEASE.md) — Reproducible release build, checksums, testnet/mainnet gates
* [docs/TESTNET.md](docs/TESTNET.md) — Prepared testnet genesis, side-by-side VPS layout, join instructions
* [docs/DEPLOY_VPS.md](docs/DEPLOY_VPS.md) — Hosting the website, explorer and pool on a single VPS (includes the live reference deployment)
* [docs/IMPROVEMENT_PLAN.md](docs/IMPROVEMENT_PLAN.md) — Consensus/tokenomics review with per-item status

---

## Workspace Crates

| Crate | Purpose |
| :--- | :--- |
| `crates/utxo` | UTXO ledger, ML-DSA-44 (FIPS 204) signatures, and native `JobEscrow` / `JobClaim` / `JobRefund` / `Challenge` covenants |
| `crates/consensus` | Block headers, deterministic `INT8` matrix generation, $O(N)$ spot-check verification, canonical hashing, integer emission/LWMA, job execution proofs |
| `crates/pouw-miner` | Cross-vendor `wgpu` (Vulkan/Metal/DX12) `INT8` GEMM compute kernel, optional CUDA `dp4a` backend, CPU fallback, and benchmark runner |
| `crates/storage` | Persistent `redb` chain & UTXO store, on-chain job payloads, and a content-addressed BLAKE3 blob store |
| `crates/node` | Full node (`run`), P2P gossip, JSON-RPC, Stratum-PRLT pool (`pool` / `pool-mine`), challenge watcher, devnet runner, and GPU benchmark |
| `crates/wallet` | CLI wallet (`keygen`, `balance`, `send`, `submit-job`, `jobs`, `refund-job`) over node JSON-RPC |

---

## Quickstart

> Requires Rust toolchain (`cargo`) and a Vulkan/Metal/DX12-capable GPU (falls back to CPU automatically if none is detected). Consensus is integer-only, so Pascal cards such as the GTX 1080 remain eligible.

## Status

Phase 3.5 consensus hardening is implemented in code: Payload weight is PoW-only, ML-DSA-44 signatures are live, job claims/challenges are proved by re-execution, consensus is integer-only, headers/txs use canonical binary hashing, timestamps are bounded, and the fee market/DoS limits are enforced. The workspace has 56 passing tests plus clippy/fmt checks. See [docs/ROADMAP.md](docs/ROADMAP.md) for the remaining external gates (independent audit, multi-vendor testnet, mainnet genesis).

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

# Optional CUDA backend (requires the CUDA toolkit; ~2x faster than the portable WGSL kernel)
cargo run -j 8 --release -p node --features cuda -- bench --dim 256 --iters 100

# Stratum-PRLT pool: run a pool node, then a worker miner against it
cargo run -j 8 --release -p node -- pool --listen 127.0.0.1:9340
cargo run -j 8 --release -p node -- pool-mine --pool 127.0.0.1:9340
cargo run -j 8 --release -p node -- pool-payout --min-payout 1000 --fee-address <OPERATOR_HEX_ADDR>

# Wallet CLI: keygen, balance, send, and submit a deterministic AI compute job
cargo run -j 8 -p wallet -- keygen --out buyer.key   # 32-byte ML-DSA-44 seed file
cargo run -j 8 -p wallet -- balance --address <HEX_ADDR>
cargo run -j 8 -p wallet -- send --key ./data/chain.key --to <HEX_ADDR> --amount 1000000
cargo run -j 8 -p wallet -- submit-job --key buyer.key --amount 500000 --dim 32 --layers 2 --min-vram-mb 6000
cargo run -j 8 -p wallet -- jobs
```

---

## License

Dual-licensed under either of:
* [MIT License](LICENSE-MIT)
* [Apache License, Version 2.0](LICENSE-APACHE)

at your option.
