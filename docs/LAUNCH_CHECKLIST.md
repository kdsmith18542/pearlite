# Launch Checklist

This checklist tracks what must be complete before the testnet is announced and
before mainnet launches.

## 1. Protocol

- [x] Chain weight is proof of work only, and the block mode is bound into the work seed.
- [x] Every block and every job claim is fully re-executed; challenges require a proven mismatch and a bond.
- [x] Emission and difficulty use integer arithmetic only.
- [x] Headers, transactions and signatures use canonical binary encoding.
- [x] Signatures are ML-DSA-44 and commit to the chain id and every spent output.
- [x] Timestamps, block size, transaction counts, job work and reorg depth are bounded.
- [x] P2P, mempool, RPC and pool resources are limited.
- [ ] The starting difficulty is set from launch measurements ([GENESIS.md](GENESIS.md) section 4).

## 2. Testnet announcement

- [x] Two independent nodes compute the same genesis hash.
- [x] `node verify` matches every block on both nodes.
- [x] A pool restart keeps its shares and gives the next block its own round.
- [x] The seed endpoint is published, and the homepage and pool page are live over HTTPS.
- [ ] A payout from unlocked block rewards is mined.

## 3. Public testnet

Hardware to cover:

| Vendor | Cards | Backends |
| :--- | :--- | :--- |
| NVIDIA Pascal | GTX 1060, 1070, 1080 | Vulkan, CUDA |
| NVIDIA Turing and newer | RTX 20 to RTX 50 series | Vulkan, CUDA |
| AMD | RX 6000 series and newer | Vulkan |
| Intel | Arc A and B series | Vulkan |
| Apple | M1, M2, M3 | Metal |
| CPU | x86_64, aarch64 | CPU fallback |

Use the per-card commands and report fields in
[HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md) section 1. Run the
bit-exact checks on each card before recording a result.

- [ ] The hardware matrix is complete.
- [ ] The [operational drills](DRILLS.md) pass with the release binaries.
- [ ] The testnet completes its soak period without a consensus split.
- [ ] Pool payouts are confirmed after the 720-block reward lock.

## 4. Genesis freeze

- [ ] The consensus constants, emission schedule and genesis target are final.
- [ ] The genesis timestamp is set to the announced launch time.
- [ ] The genesis coinbase pays nothing (no premine) and creates no `PubKeyHash` output, which could never be spent.
- [ ] `node verify` passes on a fresh chain built from the frozen genesis.
- [ ] The genesis hash is published in the README and the release notes.

## 5. Mainnet launch

- [ ] Release binaries and SHA-256 checksums are published before launch ([RELEASE.md](RELEASE.md)).
- [ ] Seed nodes, DNS, TLS certificates and the explorer are live.
- [ ] Node and pool operators have agreed on an incident and rollback procedure.
- [ ] The launch time, source and genesis are announced in advance.
