# AGENTS.md: Pearlite (`PRLT`) Contributor and Agent Guide

## Project Overview
Pearlite (`PRLT`) is a Rust-native, cross-vendor Proof-of-Useful-Work (PoUW) Layer-1 blockchain designed for consumer GPUs and real AI compute demand, avoiding data-center hardware lock-in.

## Build & Thermal Constraints
- **Always pass `-j 8`** to Cargo build/clippy/test commands to avoid excessive CPU heat:
  ```bash
  cargo fmt --all -- --check
  cargo clippy -j 8 --locked --workspace --all-targets -- -D warnings
  cargo test -j 8 --locked --workspace -- --test-threads=4
  ```
- `-j` limits compiling only; `cargo test` otherwise runs one test per hardware thread, and the mining, GEMM and ML-DSA tests keep every core busy. Keep `--test-threads=4` (lower it if the CPU runs hot). The dev profile is lightly optimized for the same reason.
- A mining test that never finishes usually means a GPU path is not bit-exact with the CPU reference (rule 1): every nonce fails verification, so the search never ends. Run `cargo test -j 8 -p pouw-miner` first.

## Workspace Crates
- `crates/utxo`: UTXO types, ML-DSA-44 (FIPS 204) signatures with legacy Ed25519 sunset, and native `JobEscrow` / `JobClaim` / `JobRefund` / `Challenge` covenants.
- `crates/consensus`: Block headers, deterministic `INT8 × INT8 → INT32` matrix generation, $O(N)$ spot-check verification, canonical binary hashing, integer LWMA/emission, and proved job execution.
- `crates/pouw-miner`: Cross-vendor `wgpu` (Vulkan/Metal/DX12) `INT8` GEMM compute kernel (`gemm_int8.wgsl`), CPU fallback, and mining/benchmarking helpers.
- `crates/storage`: Persistent `redb` chain and UTXO storage (`ChainStore`) and the BLAKE3 blob store.
- `crates/node`: Full node (`run`), JSON-RPC server, P2P block/tx gossip (handshake, idle and write timeouts, inbound and per-address peer limits), Stratum-PRLT pool with per-block payout rounds (`pool-payout`), challenge watcher, local `devnet`, and GPU `bench`.
- `crates/wallet`: CLI wallet (`keygen`, `balance`, `send`, `submit-job`, `jobs`, `refund-job`). Fees are sized from the signed transaction.

## Networks
- Until mainnet launches, deployed nodes run `--network testnet`. The explorer shows a network badge (e.g. TESTNET) on any non-mainnet chain; that badge is the only label, so do not add warning banners or notices.
- A node refuses a data directory whose genesis belongs to another network. Do not work around this; use a separate `--data-dir`.
- Testnet consensus parameters must stay identical to mainnet (60 s blocks, 720-block challenge window). Do not add per-network consensus constants.

## Invariants & Coding Rules
1. **Bit-Exact Determinism:** Any GPU kernel (`wgpu`/WGSL, CUDA, ROCm) must produce bit-identical `i32` output matching `pouw_miner::gemm_cpu` and `consensus::compute_spot_check_dot`.
2. **No Hardware Lock-In:** Never introduce consensus rules that require vendor-specific floating-point tensor instructions (e.g., Hopper/Blackwell-only FP8).
3. **License:** Dual `MIT OR Apache-2.0`. Preserve license headers and keep dependencies compatible. Licensing exceptions, if any, are recorded in the gitignored `private/` folder.
4. **CI Parity:** Always ensure `cargo fmt --all -- --check` and `cargo clippy -j 8 --workspace --all-targets -- -D warnings` pass before committing.
5. **Pearlite Naming, Not Pearl Naming:** Research papers and Pearl docs are vision-only references. Never name Pearlite concepts, constants, functions, RPC methods, or docs sections with Pearl-native protocol names (`cuPOW`, `NoisyGEMM`, `Jackpot`, `grain`, `prl1p`, `pearld`/`oyster`, cert versions). Use the Pearlite term from ARCHITECTURE.md §2.5 (e.g. `FallbackGemm`/`PaidJob`, `JobEscrow`/`JobClaim`/`Challenge`, `BlockReward`/`BlockChallenge`, `nacre`/`PRLT`, Stratum-PRLT, PRLT H/s). If a Pearl term must appear (e.g. comparing designs), always qualify it as "Pearl's X" and cite the source.
6. **Signing View Commits to Spent Outputs and Chain:** the signing digest (`PRLT-SIGN-V3`) covers the chain id (genesis hash) and every spent output's amount and lock. Any new signer must call `sign_all(key, spent, chain_id)` with the exact outputs being spent, in input order (`UtxoSet::spent_outputs` builds them), and the chain id from `ChainStore::chain_id`, `UtxoSet::chain_id` or the `chain_id` of `getchainstats`. Never sign over amounts taken on trust, and never use an all-zero chain id outside tests.
7. **Secrets From Files Only:** Keys are read from key files (`--miner-key`, `--pool-key`, wallet `--key` take paths). Never accept a secret as a command-line value or print one in logs.
8. **Cancel-Safe Network Reads:** Never read a socket inside `tokio::select!` into a local buffer; a cancelled read loses bytes and desyncs the stream. Read in a dedicated task and pass whole lines over a channel, as `p2p::read_peer_lines` does.
9. **Signature Library Is Consensus:** ML-DSA-44 signing and verification go through `aws-lc-rs` in `crates/utxo` (`SigningKey`, `verify_ml_dsa_44`) on every node. Its version is exact in `Cargo.toml`, and `.cargo/config.toml` keeps the build from linking a system AWS-LC. Upgrade it only in its own commit, with `crates/utxo/tests/ml_dsa_cross_check.rs` passing. `ml-dsa` and `libcrux-ml-dsa` are test dependencies only. Signing is randomized: to send a transaction again, resend the signed transaction, because signing again changes its txid.
10. **Public Docs Hygiene:** Public docs contain no server addresses, hostnames, SSH aliases, fee addresses, cron lines or operator runbooks, and no em dashes. Operator details live in the gitignored `private/` folder.

## GPU Kernel Performance Notes (Pascal, measured 2026-12)
Lessons from tuning a separate DP4A INT8 GEMM miner for Pearl's proof of work on the same GTX 1080 (the HashHard miner, `docs/pearl-tuning.md` on its `pearl-gpu` branch). That kernel reaches about 1.0 to 1.09e13 MAC/s at 150 W, roughly 22x the 0.445e12 recorded for `gemm_cuda.cu` in docs/HARDWARE_COMPATIBILITY.md. Its code is GPL-3.0, so copy ideas, not code, unless a licensing decision is recorded under `private/` (rule 3).
- **Profile before tuning the GEMM.** Mining runs at about 87e9 MAC/s against 445e9 for the plain 512x512 GEMM, so at 64x64x64 most of the time is outside the multiply (XOF, output hash, the one-thread-per-attempt `b3_work_hash_kernel`, launches). Time each kernel (e.g. `nsys`) first. Then measure deliberately wrong probe variants that each remove one cost (no global loads, no barrier, loads always hitting L2) to find what actually bounds the kernel.
- **Keep K contiguous for both operands in memory.** The current kernel builds each 32-bit word from four byte loads with bounds checks, and reads B down columns (`b[kk * n + gc]`). Store A row-major and B transposed (each row of Bt holds one column's K bytes), ideally written in that layout by the GPU XOF itself. Global to shared then becomes aligned 16-byte `int4` copies.
- **At n = 64 a whole matrix pair fits in shared memory** (4 KiB + 4 KiB of INT8). Load it once, use one `__syncthreads()`, then run all 64 k without further barriers. KTILE 16 costs 8 barriers per matrix.
- **Larger register tile per thread.** 4x4 accumulators reuse each loaded `int4` 4 times. 8x8 (64 accumulators, under 128 registers) halves shared-memory reads per MAC. At 64x64 that is 64 threads per matrix, so pack several matrices per block to keep occupancy.
- **What limits the tuned kernel:** L2 to SM bandwidth, then register-bank conflicts on `IDP4A`. With `LDS.128`, k-words 0 to 3 land in banks 0 to 3, so about half of IDP4A operations conflict whatever the C loop order. A register pipeline (store the next stage halfway through the current one, load two stages ahead) gained about 7 %. `prefetch.global.L1` and one 512-thread block per SM were slower.
- **Removing bank conflicts raised power draw.** A conflict-reducing operand rotation gave +6 to 7 % but hard-crashed the test PC twice at the card's default 215 W, and was stable only at `nvidia-smi -pl 150`. Run any kernel change for 30 minutes at the default power limit before keeping it.
- **CUTLASS is not a shortcut on Pascal.** CUTLASS 2.11's SIMT INT8 GEMM (`arch::Sm61`) reached at most 7.57e12 MAC/s (38 % of peak) at large shapes, with fewer bank conflicts but more shared-memory and barrier cost.
- **Peak, in MAC units:** raw IDP4A on the GTX 1080 measured 1.82e13 MAC/s, which is 91 % of 20 SMs x 128 x 4 x clock. In this repo's units (1 GOPS = 1e9 MAC/s) the ceiling is about 18,000 GOPS, as quoted in docs/HARDWARE_COMPATIBILITY.md.
- **Bit-exactness is unaffected by all of the above** (rule 1). DP4A accumulates in wrapping `i32`, so tiling and K order do not change results modulo 2^32.
