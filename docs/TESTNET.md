# Pearlite Testnet

Status: **prepared, not public.** The testnet genesis is defined in code and
verified, but no public testnet has been announced. Do not reuse mainnet keys
on testnet.

## 1. Identity

| Item | Value |
| :--- | :--- |
| Network flag | `--network testnet` |
| Genesis timestamp | `1_780_000_000` (differs from mainnet) |
| Genesis output | 0 nacre to the burn address `0x7e…7e` |
| Genesis hash | `1290318540c4bfc1fdbaffde6e06d02c5a221712780f3c0b7f002f6d86771c05` |
| Block time / difficulty | 60 s, LWMA over 60 blocks (same as mainnet) |
| Signatures | ML-DSA-44 |
| Challenge window | 720 blocks |

Testnet and mainnet have different genesis hashes, so blocks cannot be replayed
between them. The code path is covered by
`test_testnet_genesis_differs_from_mainnet`.

## 2. Running a testnet node next to a mainnet node

Use a separate data directory and separate ports:

```bash
./target/release/node pool \
  --network testnet \
  --data-dir /var/lib/pearlite-testnet/chain.redb \
  --p2p 0.0.0.0:19333 \
  --rpc 127.0.0.1:19332 \
  --public-rpc 127.0.0.1:19334 \
  --listen 0.0.0.0:19340
```

Open `19333/tcp` and `19340/tcp` only if you are inviting miners. Keep `19332`
on loopback.

## 3. Mining on testnet

```bash
cargo run -j 8 --release -p wallet -- keygen --out testnet-worker.key
cargo run -j 8 --release -p node -- pool-mine \
  --pool <TESTNET_HOST>:19340 \
  --worker-key-file testnet-worker.key
```

There is no faucet. Coins come from mining, and pool payouts start once block
rewards unlock after 720 blocks.

## 4. Checklist before announcing

- [ ] Two independent nodes compute the same genesis hash.
- [ ] At least 20 blocks mined, and `node verify` matches every block.
- [ ] Pool restart keeps shares; a payout from unlocked rewards is mined.
- [ ] Testnet genesis hash, seed endpoint and reset policy published.
- [ ] Testnet labelled **unaudited and non-incentivized** until the audit lands.
