# Pearlite Testnet (prepared, not yet announced)

Status: **testnet genesis prepared and locally verified; not a public incentivized
testnet.** Do not send mainnet funds or reuse mainnet keys.

## 1. Identity

| Item | Value |
| :--- | :--- |
| Network | `testnet` (`--network testnet`) |
| Genesis timestamp | `1_780_000_000` (distinct from mainnet) |
| Genesis value | 0 nacre to burn address `0x7e…7e` |
| Genesis hash | `1290318540c4bfc1fdbaffde6e06d02c5a221712780f3c0b7f002f6d86771c05` |
| Block time / difficulty | 60 s / LWMA 60, same as mainnet |
| Signatures | ML-DSA-44, Ed25519 sunset |
| Challenge window | 720 blocks |

Testnet and mainnet genesis hashes differ, so blocks cannot be replayed across
chains. Use fresh testnet keys anyway.

## 2. VPS layout (side-by-side with the main pool)

Do **not** reuse the main data directory or ports.

```bash
sudo install -d -o ubuntu /var/lib/pearlite-testnet
./target/release/node pool \
  --network testnet \
  --data-dir /var/lib/pearlite-testnet/chain.redb \
  --p2p 0.0.0.0:19333 \
  --rpc 127.0.0.1:19332 \
  --public-rpc 127.0.0.1:19334 \
  --listen 0.0.0.0:19340
```

Firewall only if you intend to invite miners: `19333/tcp`, `19340/tcp`.
Keep `19332` loopback-only.

## 3. Join from a GPU box

```bash
cargo run -j 8 --release -p wallet -- keygen --out testnet-worker.key
cargo run -j 8 --release -p node -- pool-mine \
  --pool <TESTNET_HOST>:19340 \
  --worker-key-file testnet-worker.key
```

The worker gets shares and blocks through the normal Stratum-PRLT protocol.
Payouts use the 720-block matured `BlockReward` outputs; there is no faucet.

## 4. Verification before announcing

- [ ] `getblock 0` hashes differ from mainnet.
- [ ] Two independent nodes compute the same genesis hash.
- [ ] Mine at least 20 blocks; `node verify` passes 20/20.
- [ ] Pool restart preserves shares; payout drill with matured rewards.
- [ ] Publish the testnet genesis hash, seed endpoint, and reset policy.
- [ ] Label it **unaudited, non-incentivized** until the Phase 4 audit lands.

## 5. What is already verified

The testnet genesis code path is covered by
`test_testnet_genesis_differs_from_mainnet`.

On the reference VPS, a side-by-side testnet instance was started on
`19333/19332/19334/19340` with `/var/lib/pearlite-testnet`, mined by the GTX 1080
through an SSH tunnel, and checked:

| Check | Result |
| :--- | :--- |
| Genesis hash | `1290318540c4bfc1fdbaffde6e06d02c5a221712780f3c0b7f002f6d86771c05` (differs from mainnet `bb758951…`) |
| Genesis lock | burn address `0x7e…7e` |
| Worker | 63 fully verified shares |
| Chain | height 18 |
| `node verify` | **18/18 block certificates matched** |
| Public exposure | none; testnet listeners stayed on loopback/tunnel and the process is stopped |

The testnet data directory remains at `/var/lib/pearlite-testnet` for the next
drill; no public announcement has been made.
