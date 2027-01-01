# Pearlite (`PRLT`)

[![CI](https://img.shields.io/github/actions/workflow/status/kdsmith18542/pearlite/ci.yml?branch=main&label=CI)](https://github.com/kdsmith18542/pearlite/actions/workflows/ci.yml?query=branch%3Amain)
[![CodeQL](https://img.shields.io/github/actions/workflow/status/kdsmith18542/pearlite/codeql.yml?branch=main&label=CodeQL)](https://github.com/kdsmith18542/pearlite/actions/workflows/codeql.yml?query=branch%3Amain)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](LICENSE-MIT)
[![Rust](https://img.shields.io/badge/Rust-1.100.1-000000?logo=rust&logoColor=white)](rust-toolchain.toml)

Pearlite is a Layer-1 Proof-of-Useful-Work (PoUW) blockchain written in Rust.
Miners secure it by multiplying matrices of 8-bit integers on ordinary graphics
cards, and buyers can pay them on chain to run deterministic INT8 compute jobs.

> **Status: pre-launch and unaudited.** A testnet is running; there is no
> mainnet. Do not use Pearlite to hold value.

## Features

* **Works on any GPU vendor.** Consensus uses only `INT8 × INT8 → INT32` integer
  arithmetic, so NVIDIA (from the GTX 10 series), AMD, Intel and Apple GPUs all
  mine under the same rules through Vulkan, Metal or DX12.
* **Paid compute on chain.** `JobEscrow` and `JobClaim` transactions let buyers
  pay miners for INT8 compute jobs. 95% of the fee goes to the miner and 5% is
  burned.
* **Full verification.** Every node re-executes the 64×64 matrix multiplication
  of every block and every claimed job.
* **Post-quantum signatures.** Transactions are signed with ML-DSA-44 (FIPS 204).
* **Fair launch.** No premine, no investor allocation and no treasury.

Block mining uses a synthetic matrix workload. Paid jobs run alongside it and are
claimed in blocks, but do not yet replace the mining work, so today Pearlite is
GPU proof of work plus a verifiable INT8 compute marketplace.

## Quickstart

You need a stable Rust toolchain and a C compiler, which builds the AWS-LC
cryptography library:

| Platform | Install |
| :--- | :--- |
| Debian or Ubuntu | `sudo apt-get install build-essential` |
| macOS | `xcode-select --install` |
| Windows | Visual Studio Build Tools with the C++ workload, and [NASM](https://www.nasm.us/) on the `PATH` |

On Windows x86-64 you can skip NASM by setting `AWS_LC_SYS_PREBUILT_NASM=1`, which
uses the assembled objects shipped with the library. CMake is not needed.

The miner uses a Vulkan, Metal or DX12 GPU when
one is available and falls back to the CPU otherwise.

### Build and test

```bash
git clone https://github.com/kdsmith18542/pearlite
cd pearlite
cargo build -j 8 --locked --release -p node -p wallet
cargo test -j 8 --locked --workspace -- --test-threads=4
```

### Benchmark your GPU

```bash
./target/release/node bench --dim 256 --iters 10
```

The benchmark also checks that the GEMM and a full mining batch match the CPU
bit for bit. Add `--backend vulkan` or `--backend cuda` to force a backend; an
explicit backend fails instead of falling back to CPU.

### Run a node

```bash
# Full node with P2P, JSON-RPC and the block explorer at http://127.0.0.1:9332/
./target/release/node run

# The same node, mining
./target/release/node run --mine

# Re-execute every block in the stored chain (stop the node first)
./target/release/node verify

# In-memory demo chain: four blocks, with a compute job escrowed in block 2 and claimed in block 3
./target/release/node devnet
```

Nodes join the testnet by default (`--network testnet`) and store the chain in
`./data/chain.redb`. To connect to other nodes, pass `--peers <HOST>:<PORT>`; see
[docs/TESTNET.md](docs/TESTNET.md).

### Mine with a pool

```bash
# Miner: connect to a pool
./target/release/node pool-mine --pool <POOL_HOST>:9340 --worker-key-file worker.key

# Operator: run a pool, then pay its workers
./target/release/node pool --listen 0.0.0.0:9340
./target/release/node pool-payout --min-payout 1000 --fee-address <OPERATOR_ADDRESS_HEX>
```

[docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) covers running a public pool and
explorer.

### Use the wallet

Amounts are in nacre (1 PRLT = 1,000,000 nacre). The CLI wallet talks to a local
node at `127.0.0.1:9332`.

```bash
./target/release/wallet keygen --out my.key
./target/release/wallet balance --address <ADDRESS_HEX>
./target/release/wallet send --key my.key --to <ADDRESS_HEX> --amount 1000000

# Compute jobs: submit, list, and reclaim an expired escrow
./target/release/wallet submit-job --key my.key --amount 500000 --dim 32 --layers 2
./target/release/wallet jobs
./target/release/wallet refund-job --key my.key --txid <ESCROW_TXID>
```

There is also a native [desktop wallet](apps/wallet-desktop/README.md):

```bash
cd apps/wallet-desktop
cargo build -j 8 --locked --release
./target/release/pearlite-wallet
```

### Optional CUDA backend

With the CUDA toolkit installed, build with `--features cuda`:

```bash
cargo run -j 8 --release -p node --features cuda -- bench --dim 512 --iters 100
```

On a GTX 1080, CUDA is over three times as fast as the default backend in this
benchmark, but mines at a similar rate. See
[docs/HARDWARE_COMPATIBILITY.md](docs/HARDWARE_COMPATIBILITY.md).

## Repository layout

| Path | Contents |
| :--- | :--- |
| `crates/utxo` | UTXO ledger, ML-DSA-44 signatures and compute-job transaction types |
| `crates/consensus` | Block headers, matrix generation, verification, difficulty, emission and job execution |
| `crates/pouw-miner` | GPU kernels (WGSL through `wgpu`, optional CUDA), CPU fallback and benchmark |
| `crates/storage` | Chain and UTXO database (`redb`) and content-addressed blob store |
| `crates/node` | Full node, P2P, JSON-RPC, mining pool, challenge watcher and command-line tools |
| `crates/wallet` | Command-line wallet and the signing library shared with the desktop wallet |
| `apps/wallet-desktop` | Native desktop wallet, built as a separate Cargo workspace |
| `web` | Homepage and block explorer, served by the node or a reverse proxy |

## Documentation

**Use**

* [Testnet](docs/TESTNET.md): network identity, running a node and mining
* [Hardware compatibility](docs/HARDWARE_COMPATIBILITY.md): GPU support, measured results and tuning
* [Desktop wallet](apps/wallet-desktop/README.md): build, features and networking
* [Running a pool and explorer](docs/DEPLOYMENT.md): server setup, payouts, upgrades and backups

**Protocol**

* [Architecture](ARCHITECTURE.md): system design, naming and tokenomics
* [Work protocol](docs/POUW_PROTOCOL.md): work function, verification and the paid-job lifecycle
* [Inference specification](docs/INFERENCE_SPEC.md): integer arithmetic for paid jobs
* [Genesis parameters](docs/GENESIS.md): consensus constants, emission and genesis blocks
* [Forge ticket](docs/FORGE_TICKET.md): research design, not part of consensus
* [References](docs/REFERENCES.md): research and background sources

**Project**

* [Roadmap](docs/ROADMAP.md) and [launch checklist](docs/LAUNCH_CHECKLIST.md)
* [Releases](docs/RELEASE.md) and [operational drills](docs/DRILLS.md)
* [Contributing](CONTRIBUTING.md) and [security policy](SECURITY.md)

## Security

Please report vulnerabilities privately. The [security policy](SECURITY.md) explains how.

## License

Dual-licensed under the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.
