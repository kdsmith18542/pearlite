# Operational Drills

Run these drills before a public launch and after any release that changes
storage, sync or the pool. Paths and service names follow
[DEPLOYMENT.md](DEPLOYMENT.md). Run the commands from `/opt/pearlite`.

## 1. Full-chain verification

Make a backup as described in [DEPLOYMENT.md](DEPLOYMENT.md#9-backups), then verify
the copy:

```bash
sudo ./target/release/node verify \
  --data-dir /var/lib/pearlite.bak-$(date +%F)/chain.redb
```

**Expected:** `OK: N block certificates fully re-executed and matched their
commitments.` The command exits with an error at the first mismatch.

## 2. Node restart

```bash
curl -s -X POST 127.0.0.1:9334 \
  -d '{"jsonrpc":"2.0","id":1,"method":"getchainstats","params":[]}'
sudo systemctl restart pearlite-pool
```

Repeat the `curl` command after the restart.

**Expected:** the height is at least as high as before, and the node continues from
the same chain.

## 3. Pool restart

```bash
sudo systemctl restart pearlite-pool
sudo cat /var/lib/pearlite/chain.pool.shares.json
sudo tail -n 3 /var/lib/pearlite/chain.pool.shares.rounds.jsonl
```

**Expected:**

* Share counts survive the restart. They are saved at most every 5 s, so a crash can
  lose up to 5 s of shares.
* A worker that reconnects with the same key keeps its count.
* The rounds file keeps every line, and the next block found adds one line.

## 4. Reorg

```bash
cargo test -j 8 --locked -p storage test_reorg
cargo test -j 8 --locked -p node test_fork_longer_than_one_response_wins_by_work
```

These tests check that a heavier chain replaces the tip and that balances and
indexes are rebuilt.

## 5. Additional pre-launch drills

- [ ] Run a live reorg with two nodes and a partitioned miner. The chain with more
      total work must win on both nodes.
- [ ] Restore a backup into a clean data directory and run `node verify` on it.
- [ ] Mine a real pool payout after the 720-block reward lock.
- [ ] Restart the pool while workers are submitting shares.
- [ ] Run the challenge game against a forged block.
- [ ] Rotate an ML-DSA-44 key.
- [ ] Flood the mempool for 24 hours.
