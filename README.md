# Pearlite (`PRLT`)

A **Rust-native, cross-vendor Proof-of-Useful-Work (PoUW) Layer-1 blockchain** built from scratch for consumer GPUs and real AI compute demand.

## Why Pearlite

Pearl's network showed that GPU matrix multiplication can secure a blockchain
([references](docs/REFERENCES.md)). Pearlite starts from the same research idea
and makes different choices for consumer hardware:

1. **No hardware lock-in.** Consensus requires only `INT8 × INT8 → INT32`
   integer arithmetic, so Pascal-era cards such as the GTX 1080 stay eligible
   alongside newer NVIDIA, AMD, Intel and Apple GPUs. Pearl's draft FP8 proposal
   (PIP-3) would favour recent data-center-class cards; Pearlite will not adopt
   FP8-only rules.
2. **Paid compute on chain.** Native `JobEscrow` and `JobClaim` covenants let
   buyers pay miners for deterministic INT8 compute. Until buyer work also
   drives block production, Pearlite describes itself as **GPU proof of work
   plus a verifiable INT8 compute marketplace**.
3. **Simple verification.** Every node re-executes each block's 64×64 GEMM and
   every job claim. Bonded challenge games add a second line of defense.

The stack is a single Rust workspace: deterministic cross-vendor GPU compute
(`wgpu` with Vulkan, Metal or DX12), ML-DSA-44 post-quantum signatures, native
UTXO covenants, canonical binary hashing and integer-only consensus.

---

## Documentation

* [ARCHITECTURE.md](ARCHITECTURE.md): system design and crate overview
* [docs/POUW_PROTOCOL.md](docs/POUW_PROTOCOL.md): work function, verification and the paid-job lifecycle
* [docs/ROADMAP.md](docs/ROADMAP.md): development phases from devnet to mainnet
* [docs/HARDWARE_COMPATIBILITY.md](docs/HARDWARE_COMPATIBILITY.md): GPU support, measured results and the PRLT H/s unit
* [docs/INFERENCE_SPEC.md](docs/INFERENCE_SPEC.md): integer-only arithmetic for paid jobs
* [docs/FORGE_TICKET.md](docs/FORGE_TICKET.md): research design for an INT8 useful-work lottery (not in consensus)
* [docs/GENESIS.md](docs/GENESIS.md): candidate genesis parameters
* [docs/TESTNET.md](docs/TESTNET.md): testnet identity and how to join
* [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md): running a pool and explorer node, with the homepage in `web/`
* [docs/DRILLS.md](docs/DRILLS.md): operational drills before launch
* [docs/AUDIT_SCOPE.md](docs/AUDIT_SCOPE.md): audit scope and launch entry criteria
* [docs/RELEASE.md](docs/RELEASE.md): reproducible release builds
* [docs/REFERENCES.md](docs/REFERENCES.md): research and background sources

---

## Workspace Crates

| Crate | Purpose |
| :--- | :--- |
| `crates/utxo` | UTXO ledger, ML-DSA-44 (FIPS 204) signatures, and native `JobEscrow` / `JobClaim` / `JobRefund` / `Challenge` covenants |
| `crates/consensus` | Block headers, deterministic `INT8` matrix generation, $O(N)$ spot-check verification, canonical hashing, integer emission/LWMA, job execution proofs |
| `crates/pouw-miner` | Cross-vendor `wgpu` (Vulkan/Metal/DX12) `INT8` GEMM compute kernel, optional CUDA `dp4a` backend, CPU fallback, and benchmark runner |
| `crates/storage` | Persistent `redb` chain & UTXO store, on-chain job payloads, and a content-addressed BLAKE3 blob store |
| `crates/node` | Full node (`run`), P2P gossip, JSON-RPC, Stratum-PRLT pool (`pool` / `pool-mine`), challenge watcher, devnet runner, and GPU benchmark |
| `crates/wallet` | CLI wallet (`keygen`, `balance`, `send`, `submit-job`, `jobs`, `refund-job`) over node JSON-RPC, and the signing library the desktop wallet uses |

The native desktop wallet lives in `apps/wallet-desktop`. It is kept outside the
Cargo workspace on purpose, so building the protocol crates does not compile a
GUI: it owns its keys, signs locally, and reaches the chain through a read-only
RPC endpoint and peer gossip. It has no browser engine.

## Front end

The node serves the front end too: the explorer at `GET /`, a homepage at
`GET /home`, and the stylesheet and scripts the pages use. The same files in
`web/` can be served by a reverse proxy instead, with the explorer proxied; see
[docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) section 5. Every response carries a
strict `Content-Security-Policy` and `nosniff`/`DENY` framing headers, RPC
replies are `no-store`, and static files are revalidated with an `ETag`.

---

## Status

Pearlite is pre-launch and unaudited. Consensus hardening is complete: chain
weight is PoW-only, ML-DSA-44 signatures are live, job claims and challenges are
proved by re-execution, consensus is integer-only, headers and transactions use
canonical binary hashing, timestamps are bounded, and fee and DoS limits are
enforced. The remaining gates (independent audit, multi-vendor testnet, mainnet
genesis) are listed in [docs/ROADMAP.md](docs/ROADMAP.md).

## Quickstart

Requires a Rust toolchain. A Vulkan, Metal or DX12 GPU is used when available;
otherwise the miner falls back to the CPU.

```bash
# Run the test suite
cargo test -j 8 --locked --workspace

# Benchmark cross-vendor INT8 GEMM on your GPU (and verify bit-exact CPU match)
cargo run -j 8 --release -p node -- bench --dim 256 --iters 10

# Fully re-execute every block's PoUW GEMM and check its output commitment
cargo run -j 8 --release -p node -- verify --data-dir ./data/chain.redb

# Serve the block explorer and JSON-RPC at http://127.0.0.1:9332/
cargo run -j 8 --release -p node -- run --data-dir ./data/chain.redb
# The homepage preview is at http://127.0.0.1:9332/home
# Add a read-only listener for a public explorer behind a reverse proxy
cargo run -j 8 --release -p node -- run --data-dir ./data/chain.redb --public-rpc 127.0.0.1:9334

# Native desktop wallet (offline keys, no browser engine)
cd apps/wallet-desktop && cargo build -j 8 --release
./target/release/pearlite-wallet

# Run a local PoUW devnet (mines blocks, creates a JobEscrow, and claims it)
cargo run -j 8 --release -p node -- devnet --blocks 4

# Run a persistent full node with P2P, JSON-RPC, LWMA retargeting, and GPU mining
cargo run -j 8 --release -p node -- run --data-dir ./data/chain.redb --mine

# Optional CUDA backend (requires the CUDA toolkit; about 2x faster than the WGSL kernel)
cargo run -j 8 --release -p node --features cuda -- bench --dim 256 --iters 100

# Until mainnet launches, add --network testnet to node commands (the explorer shows a TESTNET badge)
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
