# Pearlite Testnet

The testnet is running on two independent nodes and has not been publicly
announced. Testnet PRLT has no value, there are no mining incentives, and the
chain may be reset. The software is unaudited.

## 1. Identity

| Item | Value |
| :--- | :--- |
| Network flag | `--network testnet` (the default) |
| Genesis hash | `fe00f66b6fc0cd298869e0d7c0254931e0ec25b19d59bca802808b1122e6d047` |
| Genesis timestamp | `1_797_048_385` |
| Consensus rules | Same as mainnet: 60 s blocks, LWMA over 60 blocks, 720-block challenge window, ML-DSA-44 signatures |

Every signature commits to the genesis hash, so a testnet transaction is not valid
on mainnet. Use separate keys for each network all the same.

## 2. Reset policy

The testnet is reset only when a change makes existing blocks invalid or
unreadable. Other releases are ordinary node upgrades.

After a reset:

* The genesis hash in section 1 changes.
* Balances, pool shares and unpaid pool rewards end with the old chain. Testnet
  PRLT is never converted to mainnet PRLT.
* Nodes refuse the old data directory, so start again with an empty one.

## 3. Run a node

Build the binaries as described in the [README](../README.md#quickstart), then
create a data directory and start the node with the address of a peer:

```bash
sudo install -d -o "$USER" -m 700 /var/lib/pearlite-testnet

./target/release/node run \
  --network testnet \
  --data-dir /var/lib/pearlite-testnet/chain.redb \
  --p2p 0.0.0.0:9333 \
  --peers <SEED_HOST>:<SEED_PORT>
```

Open the P2P port (`9333/tcp`) so that other nodes can connect. Add `--mine` to
mine solo. The block explorer is at `http://127.0.0.1:9332/`.

A node refuses a data directory that belongs to another network, and does not
create a missing directory. If the default ports are taken, set `--p2p`, `--rpc`
and `--public-rpc` to free ones, and keep `--rpc` on loopback.

A node without `--mine` needs no GPU. On a shared host, these systemd settings
limit its impact on other services:

```ini
Nice=10
IOSchedulingClass=idle
CPUQuota=200%
MemoryMax=4G
ProtectSystem=strict
ReadWritePaths=/var/lib/pearlite-testnet
```

To run a pool and a public explorer, see [DEPLOYMENT.md](DEPLOYMENT.md).

## 4. Mine with a pool

```bash
./target/release/wallet keygen --out testnet-worker.key
./target/release/node pool-mine \
  --pool <POOL_HOST>:9340 \
  --worker-key-file testnet-worker.key
```

Payouts go to the address of the worker key. Block rewards unlock after 720
blocks, about 12 hours, and are then paid by the pool operator. There is no
faucet; testnet coins come from mining.

The explorer's Pool page shows the connect command, the payout rules and the
pool's share rate. Look up your payout address there to see your shares, the
estimated reward for each block, and the amounts owed and paid.

For GPU support and tuning, see
[HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md).
