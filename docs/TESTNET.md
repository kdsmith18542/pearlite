# Pearlite Testnet

Status: **running, not yet announced.** A testnet chain is running on two
independent operator nodes and is being soaked before it is opened to outside
miners. It is unaudited and non-incentivized: PRLT on testnet has no value and
the chain may be reset. Do not reuse mainnet keys on testnet.

## 1. Identity

| Item | Value |
| :--- | :--- |
| Network flag | `--network testnet` |
| Genesis timestamp | `1_796_929_351` (reset 2026-12-10; differs from mainnet + devnet) |
| Genesis output | 0 nacre to the burn address `0x7e…7e` |
| Genesis hash | `d9e2325cfede74277d8dea8064265c2a3006ac904a6aea132af4be834563f2a1` |
| Block time / difficulty | 60 s, LWMA over 60 blocks (same as mainnet) |
| Signatures | ML-DSA-44 |
| Challenge window | 720 blocks |

Testnet and mainnet have different genesis hashes, so blocks cannot be replayed
between them. The code path is covered by
`test_testnet_genesis_differs_from_mainnet`.

## 2. Running a testnet node

Use a dedicated data directory. A node refuses a data directory created for a
different network. The ports below avoid the mainnet defaults, so a testnet
node can share a host with other services:

```bash
./target/release/node pool \
  --network testnet \
  --data-dir /var/lib/pearlite-testnet/chain.redb \
  --p2p 0.0.0.0:19333 \
  --rpc 127.0.0.1:19332 \
  --public-rpc 127.0.0.1:19334 \
  --listen 0.0.0.0:19340
```

Open `19333/tcp` so other nodes can connect, and `19340/tcp` only if you are
inviting miners. Keep `19332` on loopback.

A node that only follows and verifies the chain (no pool, no mining) uses
`run` instead of `pool`, with `--peers` pointing at a seed:

```bash
./target/release/node run \
  --network testnet \
  --data-dir /var/lib/pearlite-testnet/chain.redb \
  --p2p 0.0.0.0:19333 --rpc 127.0.0.1:19332 --public-rpc 127.0.0.1:19334 \
  --peers <SEED_HOST>:<SEED_PORT>
```

On a shared host, run it at low priority. These systemd settings keep a
verify-only node out of the way of other services, including on spinning disks:

```ini
Nice=10
IOSchedulingClass=idle
CPUQuota=200%
MemoryMax=4G
ProtectSystem=strict
ReadWritePaths=/var/lib/pearlite-testnet
```

Configured peers are re-dialed after a connection ends, so a seed restart does
not isolate the node.

## 3. Mining on testnet

```bash
cargo run -j 8 --release -p wallet -- keygen --out testnet-worker.key
cargo run -j 8 --release -p node -- pool-mine \
  --pool <TESTNET_HOST>:19340 \
  --worker-key-file testnet-worker.key
```

There is no faucet. Coins come from mining, and pool payouts start once block
rewards unlock after 720 blocks. The explorer's Pool view (`/#pool`) shows the
connect command, the payout rules and, for a payout address, its shares in
recent pool blocks.

GPU miners run the whole attempt on the card and need a fraction of one CPU
core. `PEARLITE_MINE_BATCH` (1 to 4096, default 1024 on a GPU) sets the nonces
per GPU launch; see [HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md).

## 4. Checklist before announcing

- [x] Two independent nodes compute the same genesis hash.
- [x] At least 20 blocks mined, and `node verify` matches every block (checked
      on both nodes).
- [ ] Pool restart keeps shares; a payout from unlocked rewards is mined.
- [ ] Testnet genesis hash, seed endpoint and reset policy published.
- [ ] Homepage and pool page live over HTTPS, with connection instructions and
      payout rules ([ROADMAP.md](ROADMAP.md) phase 3.7).
- [x] Explorer shows a TESTNET badge on every page.
