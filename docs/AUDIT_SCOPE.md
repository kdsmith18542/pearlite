# Phase 4 Audit & Testnet Scope

Status: **external process, not complete**. This document records the entry
criteria and the work that cannot be closed from the repository alone.

## 1. Entry criteria (must all hold)

- [x] Chain weight is PoW-only; the `PaidJob` label is bound into `work_seed`.
- [x] Job claims are re-executed; challenges need a proved mismatch; miner and
      challenger bonds.
- [x] Integer emission and integer LWMA (no `f32`/`f64` in consensus).
- [x] Canonical binary encoding, 256-bit targets, median-time-past and +120 s
      timestamp rules, 720-block challenge window.
- [x] ML-DSA-44 signatures (`PqcHash`, `sig_type`, Ed25519 sunset).
- [x] Pool shares fully verified with replay protection; mempool byte and count
      caps, per-peer rate limit, 2 MB block cap, 10k tx cap, 100 job txs per
      block (including `BlockChallenge`), 1 nacre/byte relay floor.
- [x] Signing view (`PRLT-SIGN-V3`) commits to the chain id (genesis hash) and
      to every spent output's amount and lock, so signatures cannot be replayed
      across networks.
- [x] P2P: `Hello` handshake within 10 s, 5 min idle and 30 s write timeouts,
      48 of 64 slots for inbound peers and 4 per address, sync replies capped at
      8 MiB, fork blocks screened for full work at the required difficulty
      before buffering.
- [x] Pool payouts per found block (rounds file), recorded before sending and
      re-sent until mined.
- [x] Secret keys read from files only.
- [x] `Cargo.lock` tracked; CI builds/tests with `--locked`.
- [ ] Independent cryptographic & consensus audit completed.
- [ ] Public incentivized multi-vendor testnet completed.
- [ ] Genesis parameters frozen and published before launch (candidate in [GENESIS.md](GENESIS.md)).

## 2. Audit scope to agree

1. UTXO covenant transitions: `JobEscrow` to `JobClaim`, `Challenge` or
   `JobRefund`; `BlockReward` to `BlockChallenge`.
2. ML-DSA-44 verification path, signature malleability, and the Ed25519 sunset
   boundary. The current `ml-dsa 0.1.3` crate is pure Rust but upstream warns it
   has **never been independently audited**; include a dependency review and
   decide whether to keep it, pin it, or switch to an audited FIPS 204
   implementation before mainnet.
3. Canonical encoding and domain separation (`work_seed`, `txid`,
   `signing_digest`, `block_hash`), including the chain id and spent outputs
   committed by `PRLT-SIGN-V3`.
4. Full verification is mandatory on every production node (the `--light-verify`
   mode was removed to prevent split-brain consensus). Job claims are
   data-available in the claim itself; the coinbase subsidy is required in
   exact-window `BlockReward` outputs. Review the remaining test-only
   `set_full_verification(false)` path.
5. LWMA 60 + timestamp rules under a >50% adversary; emission issuance bounds.
6. Mempool/P2P DoS: byte caps, fee-rate eviction, per-peer throttle, oversized
   message rejection, peer slot limits, handshake and idle timeouts, fork
   buffering limits, and cancel safety of the peer read path.
7. Pool share verification and per-block payout accounting (no replay, no
   forgery, no double payment, orphaned rounds carried forward, value
   conserved across chained payout transactions).
8. Block sync and reorg from a fork point, including forks longer than one sync
   response.
9. GPU kernel bit-exactness across Pascal/Ampere/Ada/RDNA/Metal, including
   driver-version drift.

## 3. Testnet matrix (external hardware)

| Vendor | Cards | What is tested |
| :--- | :--- | :--- |
| NVIDIA Pascal | GTX 1060/1070/1080 | floor card, Vulkan + CUDA `dp4a` |
| NVIDIA Turing/Ampere/Ada | RTX 2060/3060/4090 | wgpu + CUDA paths |
| AMD | RX 6000/7000/8000 | wgpu Vulkan; HIP after audit |
| Intel | Arc A/B | wgpu Vulkan |
| Apple | M1/M2/M3 | Metal |
| CPU | x86_64 / aarch64 | reference fallback |

Drills: reorg at the tip, restart from disk, pool restart mid-share, challenge
game with a forged block, ML-DSA key rotation, and a 24-hour mempool flood.

## 4. Genesis freeze checklist

- Supply schedule constants, `DECIMALS`, `CHALLENGE_WINDOW`,
  `POUW_MATRIX_DIM`, `MAX_BLOCK_BYTES`, `MAX_JOB_TXS_PER_BLOCK`,
  `MIN_RELAY_FEE_PER_BYTE`, and the launch timestamp/target.
- Reproducible release binaries + checksums.
- Seed nodes, DNS, TLS certificate, explorer link.
- Announce launch time and publish source/genesis before it.

## 5. Why this cannot be marked done here

The audit, testnet, and mainnet need independent reviewers, external GPU
hardware, and operators. The repository can only freeze scope, provide the
regression tests, and publish the operator documentation.
