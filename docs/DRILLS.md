# Operational Drills

Run these drills against the frozen genesis and the release binary before the
public testnet, and repeat them after any release that touches storage, sync or
the pool. Paths assume the layout in [DEPLOYMENT.md](DEPLOYMENT.md).

## 1. Full-chain verification

```bash
cp -a /var/lib/pearlite /tmp/pearlite-verify
./target/release/node verify --data-dir /tmp/pearlite-verify/chain.redb
rm -rf /tmp/pearlite-verify
```

Expected: `OK: N block certificates fully re-executed and matched their
commitments.` The verifier re-runs every block's GEMM on the CPU and exits
non-zero on the first mismatch. Running it on a copy avoids stopping the node.

## 2. Restart and persistence

```bash
sudo systemctl restart pearlite-pool
curl -s -X POST 127.0.0.1:9334 \
  -d '{"jsonrpc":"2.0","id":1,"method":"getchainstats","params":[]}'
```

Expected: `height`, `tip_hash`, supply and UTXO count are unchanged.

## 3. Pool restart and share persistence

```bash
sudo systemctl restart pearlite-pool
cat /var/lib/pearlite/chain.pool.shares.json
```

Expected: share counts survive the restart. The file is written atomically
(temporary file, then rename) at most every 5 s, so up to 5 s of shares can be
lost on a crash. A worker that reconnects with the same key keeps its count.

Each block the pool finds is appended to `chain.pool.shares.rounds.jsonl` with
the shares that earned it. The file must keep every line across restarts, and
the next block after a restart must get its own line.

## 4. Reorg

Covered by tests:

```bash
cargo test -j 8 --locked -p storage test_reorg
cargo test -j 8 --locked -p node test_fork_longer_than_one_response_wins_by_work
```

They check that a heavier chain replaces the tip and rebuilds the UTXO set and
indexes, that a fork is applied from the fork point, and that a fork longer than
one sync response wins only by total work.

## 5. Pre-launch checklist

- [ ] Drills 1 to 4 pass on the frozen genesis and release binary.
- [ ] Live reorg drill with two nodes and a partitioned miner.
- [ ] A chain backup restored into a clean data directory passes `node verify`.
- [ ] A real pool payout is mined after the 720-block reward lock.
