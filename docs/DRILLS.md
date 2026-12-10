# Operational Drills (current chain)

Status: **drilled on the 20-block hosted chain (2026-12-10)**. Repeat every
drill against the frozen genesis candidate before the public testnet.

## 1. Full-chain verification

```bash
sudo systemctl stop pearlite-pool
/opt/pearlite/target/release/node verify --data-dir /var/lib/pearlite/chain.redb
sudo systemctl start pearlite-pool
```

Observed: `OK: 20 block certificates fully re-executed and matched their
commitments.` The verifier is CPU-only on the VPS and exits non-zero on the
first mismatch.

## 2. Restart / persistence

```bash
sudo systemctl restart pearlite-pool
sleep 2
curl -s -X POST 127.0.0.1:9334 \
  -d '{"jsonrpc":"2.0","id":1,"method":"getchainstats","params":[]}'
```

Observed: service active, `height` and `tip_hash` unchanged across restarts,
UTXO/supply counters preserved. The pool key is a 32-byte ML-DSA seed in
`chain.redb.pool.key`; back it up offline.

## 3. Pool-restart / share persistence

```bash
sudo systemctl restart pearlite-pool
sleep 2
cat /var/lib/pearlite/chain.pool.shares.json
```

Observed: the share file survives the restart and is flushed atomically
(temp file + rename) at most every 5 s. A worker reconnects with the same
ML-DSA key and continues from its recorded share count.

## 4. Reorg

The consensus reorg path is exercised by
`test_reorg_to_heavier_chain_rebuilds_utxos_and_indexes`:

```bash
cargo test -j 8 -p storage test_reorg_to_heavier_chain
```

It builds a heavier alternative chain (same genesis, four new blocks), calls
`try_reorg_full_chain`, and asserts the tip, UTXO balances, tx index, and old
transaction removal are all rebuilt. A live two-node reorg drill is scheduled
for the multi-vendor testnet.

## 5. Pre-launch checklist

- [ ] Repeat 1–4 on the frozen genesis/release binary.
- [ ] Run the reorg drill with two real peers and a partitioned miner.
- [ ] Restore a chain backup into a clean data directory and verify.
- [ ] Confirm the 720-block pool payout lag with a real payout.
