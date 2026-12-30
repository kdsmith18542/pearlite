# Pearlite (`PRLT`) Architecture

Pearlite is a Layer-1 Proof-of-Useful-Work (PoUW) blockchain for cross-vendor
consumer GPUs and paid INT8 compute. This document describes the system design.
The work function is specified in
[docs/POUW_PROTOCOL.md](docs/POUW_PROTOCOL.md) and the network parameters in
[docs/GENESIS.md](docs/GENESIS.md).

---

## 1. Design choices

| Area | Pearlite | Pearl, for comparison ([references](docs/REFERENCES.md)) |
| :--- | :--- | :--- |
| **Hardware** | `INT8 × INT8 → INT32` arithmetic on any GPU through `wgpu` (Vulkan, Metal, DX12), with an optional CUDA backend | Pearl's draft PIP-3 proposal uses FP8, which targets recent data-center-class GPUs |
| **Work** | A deterministic INT8 matrix multiplication per attempt, plus paid compute jobs through native transactions | Pearl's lottery over noised matrix multiplications |
| **Verification** | Every node re-executes every block and every job claim | Pearl's Plonky2 certificates |

Integer accumulation gives identical results on every GPU and CPU. Floating-point
results can differ between vendors, architectures and compiler flags, so
consensus never uses floating point.

---

## 2. Workspace structure

```text
pearlite/
├── crates/
│   ├── utxo/            UTXO types, transactions, covenants, ML-DSA-44 signatures
│   ├── consensus/       Block headers, work verification, difficulty, emission, job execution
│   ├── pouw-miner/      wgpu INT8 GEMM engine, optional CUDA backend, CPU fallback, benchmark
│   ├── storage/         redb chain and UTXO store, BLAKE3 blob store
│   ├── node/            Full node, P2P, JSON-RPC, Stratum-PRLT pool, challenge watcher, CLI
│   └── wallet/          CLI wallet and shared signing library
├── apps/wallet-desktop/ Native desktop wallet (separate Cargo workspace)
├── web/                 Homepage and block explorer
└── docs/                Specifications and guides
```

## 2.5 Naming

Pearlite is an independent project and uses its own names in code and
documentation.

| Term | Meaning |
| :--- | :--- |
| `PRLT` | The coin. 1 PRLT = 1,000,000 nacre |
| **nacre** | The minor unit; all amounts are integers in nacre |
| `FallbackGemm` / `PaidJob` | The two block modes: a plain block, or one whose header names a job claimed in it |
| `PouwCertificate` | The work proof in a block header |
| `BlockReward` / `BlockChallenge` | The bonded block reward, and the fraud proof that can take it |
| `JobEscrow` / `JobClaim` / `JobRefund` / `Challenge` | The paid-job transactions |
| `PqcHash` | An output locked to an ML-DSA-44 key; an address is `BLAKE3(public key)`, 32 bytes |
| Stratum-PRLT | The pool protocol (`pool`, `pool-mine`, `pool-payout`) |
| **PRLT H/s** | The hashrate unit: 1 H = 1 INT8 multiply-accumulate, `64^3` per attempt |

When a comparison needs one of Pearl's terms, write it as "Pearl's X" and cite
the source.

---

## 3. Ledger

The ledger is a UTXO set with native transaction types instead of a smart-contract
VM. `Coinbase` pays the block subsidy and fees. The other types are:

1. **`Transfer`**: a standard spend. Outputs are `PqcHash` locks signed with
   ML-DSA-44 (FIPS 204). Ed25519 inputs and outputs (`PubKeyHash`) are rejected
   from height 1.
2. **`JobEscrow`**: a buyer locks the payment for a compute job. The output holds:
   * `model_hash` and `input_hash`: hashes of the job's weights and input,
   * `work_units`: the declared amount of work (informational),
   * `expiry_height`: the last height at which the job can be claimed,
   * `buyer_pubkey_hash`: the refund recipient,
   * `min_vram_mb`: the VRAM a miner should have (default 6,000 MB). Miners use it
     to choose jobs; consensus does not check it.
3. **`JobClaim`**: a miner spends the escrow and publishes `output_hash`,
   `layer_roots` (one BLAKE3 hash per layer) and the job payload. The payload must
   match the escrow's hashes, and every node re-executes it and checks every
   root. The payment, less the 5% burn, becomes a `ChallengeLocked` output that
   the miner can spend after `CHALLENGE_WINDOW` (720 blocks).
4. **`JobRefund`**: the buyer reclaims an unclaimed escrow once the block height is
   above `expiry_height`. Nothing is burned.
5. **`BlockChallenge`**: takes the `BlockReward` bond of a block whose output
   commitment is forged. Nodes re-execute the challenged block and reject the
   challenge if the commitment is correct.
6. **`Challenge`**: takes a `ChallengeLocked` claim whose committed layer output is
   wrong. The challenger names one layer, supplies the correct output hash and
   adds a bond of at least 10,000 nacre. Nodes re-execute the payload and reject
   the challenge if the claim is correct. A successful challenger receives the
   claim and gets the bond back.

---

## 4. Consensus

### 4.1 Block header

A header commits to `height`, `prev_hash`, `merkle_root`, `timestamp`,
`difficulty_target`, `nonce` and a certificate, `pouw_cert`:

* `mode`: `FallbackGemm` or `PaidJob { job_txid, output_hash }`
* `matrix_dim`: always 64, so every attempt is the same amount of work
* `output_commitment`: BLAKE3 hash of the full `i32` output matrix
* `spot_checks`: exactly 8 `(row, col, value)` entries at positions derived from
  the work seed and the commitment
* `work_hash`: `BLAKE3(work_seed || output_commitment)`, which must not exceed
  `difficulty_target`

### 4.2 Validation rules

* **Chain weight** is proof of work only. `PaidJob` blocks get no extra weight.
* **Full verification** is mandatory. Every node re-executes the matrix
  multiplication of each block and the payload of each job claim. A node refuses
  to start with full verification turned off.
* **Block reward bond.** The subsidy must be paid into `BlockReward` outputs that
  unlock exactly `CHALLENGE_WINDOW` blocks later.
* **Paid-job mode.** A `PaidJob` header needs exactly one matching `JobClaim` in
  the block. The mode is part of the work seed, so it cannot be changed after
  mining.
* **Job limits.** A payload has a matrix dimension of at most 64 and at most 16
  layers. A block carries at most 100 job transactions and 8,388,608 job MACs.
* **Block limits.** 2,000,000 bytes and 10,000 transactions.
* **Timestamps** must be later than the median of the last 11 blocks, not older
  than the parent, and at most 120 s ahead of the local clock.
* **Difficulty** retargets every block with an LWMA over 60 blocks, applied to the
  average target of the window, using full 256-bit targets.
* **Reorgs** deeper than 720 blocks are refused.

### 4.3 Encoding and signatures

Headers, transactions and signing data use versioned canonical binary encodings:
`PRLT-HEADER-V2`, `PRLT-TX-V1` and `PRLT-SIGN-V3`. A signature commits to the
amount and lock of every spent output and to the chain id (the genesis block
hash). A signature made for one network is therefore invalid on every other, and
a wallet given wrong input amounts produces an invalid transaction instead of
overpaying the fee.

### 4.4 Networking

* Peers exchange newline-delimited JSON. A peer must send `Hello` with its genesis
  hash and network name within 10 s, and peers on another network are dropped.
* Peers send `Hello` every 60 s. A peer that is silent for 5 minutes, or that does
  not accept a message for 30 s, is dropped.
* A node has 64 peer slots, of which 48 accept inbound connections, at most 4 per
  address. Configured peers are re-dialed after a disconnect.
* Sync uses block locators, so only the part of the chain that differs is sent.
  Replies are capped at 2,000 blocks and 8 MiB.
* Blocks of a competing fork are buffered only if they carry full work at the
  required difficulty. The fork is applied as one reorg if it has more total work.
* Inbound addresses that repeatedly send malformed data or invalid blocks are
  banned for 24 hours.
* `node run` includes a challenge watcher that re-executes bonded blocks and
  claims and publishes a challenge when it finds a mismatch.

### 4.5 Mempool and fees

* Minimum relay fee: 1 nacre per byte. Challenges are exempt.
* Maximum transaction size: 100,000 bytes.
* The mempool holds up to 10,000 transactions or 32 MiB and evicts the lowest fee
  rate first. Blocks are filled in fee-rate order.

### 4.6 Mining pool

* Workers receive a new work template within 2 s of any tip change and switch to it
  at once. The pool pings quiet connections every 60 s and drops a worker that has
  been silent for 15 minutes.
* A share is a complete `PouwCertificate` under a target 4 times easier than the
  network target. The pool re-executes every share in full. A share that meets the
  network target is submitted as a block.
* The pool records each block it finds with the shares that earned it, and
  `pool-payout` splits that block's reward among them once it unlocks. Every
  payout is recorded before it is sent, so an interrupted run does not pay twice.
* The pool claims open paid jobs in its templates. The payment is shared like the
  block reward.

---

## 5. Tokenomics

| Item | Value |
| :--- | :--- |
| Target block time | 60 s |
| Starting reward | 347 PRLT per block |
| Launch ramp | Linear from zero over the first 30,000 blocks; the unpaid part is never minted |
| Decay | Smooth, halving about every 2,000,000 blocks |
| Tail emission | 10 PRLT per block, permanent (about 0.5% a year) |
| Supply | About 1,000,000,000 PRLT from the decay curve, plus the uncapped tail |
| Job fees | 95% to the miner, 5% burned |
| Reward lock | 720 blocks (about 12 hours) for block rewards and job claims |
| Decimals | 6 (1 PRLT = 1,000,000 nacre) |
| Premine, investor allocation, treasury | None |
| Pool fee | Set by each pool operator; `pool-payout` defaults to 1% |
