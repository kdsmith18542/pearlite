# Pearlite (`PRLT`) Development Roadmap

## Phase 0: Core prototype (done)
- [x] Workspace architecture (`utxo`, `consensus`, `pouw-miner`, `storage`, `node`, `wallet`).
- [x] UTXO model with native `JobEscrow`, `JobClaim`, `JobRefund` and `Challenge` covenants.
- [x] Deterministic `INT8 × INT8 → INT32` matrix work with Fiat-Shamir spot checks.
- [x] Cross-vendor `wgpu` (Vulkan/Metal/DX12) compute shader with a bit-exact CPU fallback.
- [x] Local devnet and GPU benchmark CLI.

## Phase 1: Persistent node, P2P and difficulty (done)
- [x] **Storage:** `redb` block, UTXO and header store with heaviest-work reorg handling.
- [x] **P2P:** TCP gossip for blocks, transactions and job payloads. Sync uses a block locator, so only the part of a chain that differs is sent, and forks longer than one response are collected and applied from the fork point when they carry more work.
- [x] **Difficulty:** integer LWMA over 60 blocks with full 256-bit targets, targeting 60 s blocks.
- [x] **JSON-RPC:** `getinfo`, `getblock`, `getbalance`, `getmempool`, `sendrawtx` and more in `crates/node/src/rpc.rs`.

## Phase 2: Paid compute and fraud proofs (done)
- [x] **Fixed work dimension:** `POUW_MATRIX_DIM = 64` is enforced on every block certificate.
- [x] **Deterministic compute jobs:** multi-layer `INT8 × INT8 → INT32` jobs (`ComputeJobPayload`, `execute_compute_job`), mined automatically by `node run --mine` and submitted with `wallet submit-job`.
- [x] **Job payload registry:** `submitjobpayload` and `getjobs` RPCs and P2P payload relay. Nodes accept a relayed payload only when an open `JobEscrow` pays for it.
- [x] **Blob store:** content-addressed BLAKE3 `BlobStore` with `putblob` / `getblob` RPCs for model weights and inputs.
- [x] **Challenge watcher:** background verifier (`crates/node/src/watcher.rs`) that re-executes claims and blocks and publishes challenges on a mismatch.
- [x] **PoW-only chain weight:** `PaidJob` is a validated label bound into the work seed, not extra weight.
- [x] **Full verification:** every node re-executes every block's GEMM and every job claim on commit and reorg; `node verify` re-audits a stored chain.
- [x] **Bonded block rewards:** every coinbase is locked as `BlockReward` for `CHALLENGE_WINDOW` blocks, and a proved `BlockChallenge` pays the bond to the challenger.

## Phase 3: GPU kernels and pool (done)
- [x] **Tiled WGSL kernel:** shared-memory tiling with register blocking and packed `i8` uploads (286 GOPS at 512×512 on a GTX 1080, bit-exact).
- [x] **Optional CUDA backend:** feature-gated `__dp4a` kernel (645 GOPS at 512×512 on a GTX 1080, bit-exact).
- [ ] **Optional ROCm/HIP backend:** deferred until AMD hardware is available to build and verify it.
- [x] **Stratum-PRLT pool:** `node pool`, `node pool-mine` and `node pool-payout` (`crates/node/src/pool.rs`). Shares are fully re-executed and replay-protected. Each found block is recorded with the shares that earned it, and its reward is paid to those shares once the 720-block lock ends; an optional pool fee goes to a separate operator address.
- [x] **Explorer:** `GET /` serves a self-contained explorer backed by `getchainstats`, `getblockhash`, `gettransaction` and `getaddresshistory` (newest first, paged with a `before` cursor); the block list pages with Newer and Older. Operator guide: [DEPLOYMENT.md](DEPLOYMENT.md).

## Phase 3.5: Consensus hardening (done)
- [x] **ML-DSA-44 signatures** (FIPS 204) with `PqcHash` locks; legacy Ed25519 is sunset at height 1 (no Ed25519 spends and no new Ed25519 outputs). The key derivation is pinned to the IETF ML-DSA-44 example vector, and signing keys are wiped from memory on drop.
- [x] **Proved job challenges:** claims carry the payload and per-layer roots; a challenge needs a proved layer mismatch and a `MIN_CHALLENGE_BOND`.
- [x] **No floating point in consensus:** integer emission and integer LWMA.
- [x] **Canonical binary encoding** for headers, transactions and signing (`PRLT-HEADER-V2`, `PRLT-TX-V1`, `PRLT-SIGN-V3`, which commits to the spent outputs and the chain id).
- [x] **Timestamp rules:** 11-block median-time-past lower bound, a monotonic per-block timestamp, and a +120 s future limit.
- [x] **Tokenomics:** 347 PRLT starting reward, 30,000-block launch ramp, 10 PRLT tail, 5% job fee burn, 720-block reward lock, 6 decimals, no premine or treasury.
- [x] **Fee market and DoS limits:** 2 MB blocks, 10,000 txs and 100 job txs per block, 1 nacre/byte relay floor, fee-rate ordering, mempool caps with eviction, per-peer rate limits, checked coinbase arithmetic.
- [x] **RPC hardening:** writes are loopback-only and refused when a browser `Origin` is present; `--public-rpc` is a read-only listener.
- [x] **Job claim privacy:** claims are never relayed, so a revealed result cannot be copied and re-signed by another miner.
- [x] **Reproducible builds:** `Cargo.lock` is tracked and CI uses `--locked`.

## Phase 3.6: Useful work and hardware (in progress)
- [ ] **INT8 useful-work lottery:** a deterministic forge-ticket prototype exists in `consensus::forge` ([FORGE_TICKET.md](FORGE_TICKET.md)). It is not used by consensus until the INT8 noise security analysis is complete.
- [x] **Integer-only inference spec:** [INFERENCE_SPEC.md](INFERENCE_SPEC.md).
- [x] **GTX 1080 floor card and PRLT H/s unit:** [HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md).
- [x] **VRAM policy:** 512 MB consensus working set; jobs declare `min_vram_mb` and miners skip jobs above their budget.
- [ ] **Cross-vendor tensor path:** optional, only if bit-exact; waiting on AMD and Intel hardware.

## Phase 3.7: Public web presence (planned, before the testnet is announced)

Served by the same host as the pool and explorer, behind the reverse proxy.

- [x] **Domain and TLS:** HTTPS for the site and explorer; DNS names for the P2P seeds and the pool endpoint.
- [x] **Homepage:** `web/index.html`, a static page explaining what Pearlite is (GPU proof of work with verifiable INT8 compute jobs), its testnet status, and links to the explorer, pool page, repository and docs. Wording follows the naming rules in [ARCHITECTURE.md](../ARCHITECTURE.md) section 2.5.
- [x] **Pool page:** the explorer's Pool view shows the connect command (host from the page, port from the pool), hardware notes, the payout rules (per-block rounds, 720-block lock, minimum payout, opt-in fee), recent pool blocks with their unlock heights, and a lookup by payout address.
- [x] **Pool statistics:** read-only `getpoolstats` RPC: workers and shares in the open round, total shares, blocks found, rounds awaiting unlock, next unlock height and recent pool blocks. Served from memory (no file reads per query) and free of worker connection details.
- [x] **Per-worker lookup:** `getpoolworker <address>` returns the address's shares in the open round and in total, and its part of each of the last 32 pool blocks with unlock status. Payouts show in the address history.
- [x] **One front end:** a shared stylesheet and hash-routed views for the explorer and Pool page, a strict `Content-Security-Policy` with `nosniff`, framing and referrer headers, `ETag` revalidation, `no-store` RPC replies, and a compact `getblockheader` block list so a page of blocks does not transfer every transaction.
- [x] **Static or node-served:** the pages use relative asset paths, so a reverse proxy can serve `web/` and keep `/explorer/` proxied to the node, or the node can serve the whole site.
- [ ] **Explorer link from the README:** blocked by AGENTS rule 9, which keeps hostnames out of public docs; the site links itself, and this needs an operator decision rather than code.
- [x] **Desktop wallet:** `apps/wallet-desktop`, a native offline wallet with no browser engine. It opens on the DNS seeds with no node selection: reads default to the seed node's published read-only endpoint (a local node at `127.0.0.1:9332` takes over when it answers, keeping queries private), and broadcasts try a local node first, then the seeds directly. Endpoints live behind a Settings window. Built and tested: 23 unit tests pass.
- [x] **Compile and verify:** `cargo fmt`, `clippy -j 8 --locked --workspace --all-targets -- -D warnings` and all 124 workspace tests pass; `node` and `wallet` build in release; the node was run locally and its routes, headers, `ETag` revalidation, 404/405 switch and write refusal were checked over HTTP.
- [ ] **Exercising the desktop wallet by hand:** it compiles and its logic is unit-tested, but nobody has yet clicked through the window against a live node.
- [x] **Fifth pass (node-local, no reset):** P2P fork buffering now enforces per-block height and prev-link continuity inside a chunk, from-genesis reorgs respect the depth bound they previously skipped, and block replies are charged against a node-wide 64 MiB/s egress budget. Verified by tests and by a live sync from 0 to the tip with no rejected chunks.
- [x] **Fourth pass (node-local, no reset):** block commit no longer deserializes the whole UTXO set. An authoritative in-memory set is loaded once, mutated in place, invalidated on reorg and on any failed commit, and revalidated against the chain id. Proven by a test (at most one reload across a run of blocks) and by a full 612-block network sync that matched the live tip, supply and UTXO count exactly and then re-verified every block.
- [x] **Third hardening pass (node-local, no reset):** single-flight `getnetworkhashps` (512 concurrent calls in 0.67 s), payout ledger cached on `(mtime, len)` and invalidated on rewrite, `Authorize` logged once per connection, a 120 s per-line P2P deadline so a partial line cannot be trickled into residence, and a node-wide 512 MiB fork-buffer budget shared by all peers.
- [x] **Second hardening pass (node-local, no reset):** RPC dispatch moved to a bounded blocking pool, fraud proofs re-proved at mempool admission and again at template build, watcher claim caching, pool share rate limiting with nonce dedupe, and seed zeroization. Verified under load: 96 concurrent clients left P2P handshakes at 17 ms; 3,000 junk shares were throttled to 7 while a real worker kept mining.
- [x] **Reset validated on the live chain:** the new consensus rules mined 612 blocks (past the point where difficulty converged) and `node verify` fully re-executed every one, matching every commitment.
- [x] **Hardening pass on the review findings:** RPC response timeouts and byte-bounded replies, accept loops that survive transient errors, poison-proof locks, JSON-aware `NewTx` bounds, a global verification budget, atomic blob writes, job-claim payload binding against the escrow, rejection of unspendable coinbase outputs, duplicate-txid rejection, pinned genesis hashes and decay constants, and payout/pre-auth pool fixes. Remaining open items are tracked in the internal review notes.

## Phase 4: Audit, public testnet and fair-launch mainnet

Entry criteria are in [AUDIT_SCOPE.md](AUDIT_SCOPE.md) and the drills in [DRILLS.md](DRILLS.md).

- [ ] Genesis parameters frozen ([GENESIS.md](GENESIS.md)).
- [ ] Audit scope agreed and a code freeze date set.
- [ ] **Independent cryptographic and consensus audit.** Release packaging is ready ([RELEASE.md](RELEASE.md)).
- [ ] **Public testnet** ([TESTNET.md](TESTNET.md)) across GTX 10-series, RTX 20 to 50, AMD RX 6000 to 8000 and Intel Arc.
- [ ] **Fair-launch mainnet:** 0% premine, 0% VC allocation, 100% mined.
