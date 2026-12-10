# Running a Pearlite Pool and Explorer

This guide covers running one `node pool` process that serves the block
explorer, read-only JSON-RPC, P2P and the Stratum-PRLT pool on a single server.
GPU miners connect from their own machines with `node pool-mine`.

Pearlite has not launched a public network yet. Treat any deployment as a test
deployment until the audit and genesis freeze in [AUDIT_SCOPE.md](AUDIT_SCOPE.md)
are complete.

## 1. Requirements

| Resource | Minimum | Notes |
| :--- | :--- | :--- |
| CPU | 2 vCPU | Block verification at `POUW_MATRIX_DIM = 64` is about 262k MACs per block |
| RAM | 2 GiB | The node uses about 150 MiB under pool load |
| Disk | 40 GB SSD | Chain plus explorer indexes |
| GPU | none | The server only verifies; mining runs on separate GPU machines |

## 2. Architecture

`node pool` starts P2P, JSON-RPC, the pool protocol and the explorer in one
process. The chain database (`redb`) takes an exclusive lock, so a second process
cannot open it; one process keeps the explorer and the pool on the same tip.

```text
browsers  --80/443-->  reverse proxy  -->  127.0.0.1:9334 (read-only RPC + explorer)
workers   --9340--------------------------> pool
peers     --9333--------------------------> P2P
local wallet tools ----------------------> 127.0.0.1:9332 (write RPC, loopback only)
```

| Port | Bind | Purpose |
| :--- | :--- | :--- |
| 9333 | public | P2P |
| 9340 | public | Stratum-PRLT pool |
| 9334 | loopback | Read-only RPC and explorer, behind the reverse proxy |
| 9332 | loopback | Write RPC (`sendrawtx`, `submitjobpayload`, `putblob`) |

## 3. Build

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
sudo apt-get update && sudo apt-get install -y build-essential pkg-config

git clone <REPOSITORY_URL> pearlite
cd pearlite
cargo build -j 4 --locked --release -p node -p wallet
```

Do not pass `--mine` on the server. Release binaries and checksums can also be
built with `scripts/release.sh` (see [RELEASE.md](RELEASE.md)).

## 4. Run as a service

Create a dedicated user and data directory:

```bash
sudo useradd --system --home /opt/pearlite --shell /usr/sbin/nologin pearlite
sudo install -d -o pearlite -m 700 /var/lib/pearlite
```

`/etc/systemd/system/pearlite-pool.service`:

```ini
[Unit]
Description=Pearlite pool and explorer node
After=network-online.target
Wants=network-online.target

[Service]
User=pearlite
WorkingDirectory=/opt/pearlite
ExecStart=/opt/pearlite/target/release/node pool \
  --network testnet \
  --data-dir /var/lib/pearlite/chain.redb \
  --p2p 0.0.0.0:9333 --rpc 127.0.0.1:9332 \
  --public-rpc 127.0.0.1:9334 --listen 0.0.0.0:9340 \
  --pool-fee-bps 100
Restart=always
RestartSec=5
LimitNOFILE=65535

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now pearlite-pool
```

Until the mainnet launch, run `--network testnet`. The explorer then shows a
testnet badge on every page. A node refuses to start on a data directory created for a different network.

Files the node writes next to `--data-dir`:

| File | Contents |
| :--- | :--- |
| `chain.redb` | Chain, UTXO set and explorer indexes |
| `chain.redb.pool.key` | Pool signing key (ML-DSA-44 seed). Keep it mode `600` and back it up offline |
| `chain.pool.shares.json` | Share counts per worker, flushed at most every 5 s |
| `chain.pool.shares.rounds.jsonl` | One line per block the pool found, with the shares that earned it |
| `chain.pool.shares.paid.json` | Payout ledger (see section 7) |
| `chain.blobs/` | Content-addressed job payload blobs |

## 5. Reverse proxy and explorer

The node serves a self-contained explorer at `GET /` on the same origin as the
RPC. Proxy only the read-only listener. The layout below serves the static
homepage from `web/` at `/`, the explorer at `/explorer/` and the JSON-RPC API
at `/rpc` (the homepage reads live figures from it):

```nginx
server {
  listen 80;
  server_name example.org;
  root /var/www/pearlite;   # copy of the repository's web/ folder

  location / { try_files $uri $uri/ =404; }

  location = /explorer { return 301 /explorer/; }
  location /explorer/ {
    proxy_pass http://127.0.0.1:9334/;
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
  }
  location = /rpc {
    proxy_pass http://127.0.0.1:9334/;
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
  }
  location = /health { proxy_pass http://127.0.0.1:9334/health; }
}
```

Copy the homepage with `sudo cp -r web/. /var/www/pearlite/` after each
update. The explorer sends its RPC calls to a relative path, so it works both
at the node's own root and under `/explorer/`.

Add TLS with your usual tool (for example `certbot --nginx`).

On a `node pool` server the explorer also has a Pool view (`/#pool`): pool
statistics from `getpoolstats`, the connect command with the pool port, the
payout rules, recent pool blocks with their unlock heights, and a lookup by
payout address (`getpoolworker`). Both RPCs are read-only and expose share
counts by payout address only, never connection details.

RPC access rules:

* The read-only listener (`--public-rpc`) refuses every write method, so a proxy
  cannot relay writes.
* The write listener (`--rpc`) accepts writes only from loopback clients that send
  no browser `Origin` header. Never bind it to a public address.
* JSON-RPC has no authentication. Expose read methods only.

## 6. Firewall

```bash
sudo ufw default deny incoming
sudo ufw allow 22/tcp
sudo ufw allow 80,443/tcp
sudo ufw allow 9333/tcp
sudo ufw allow 9340/tcp
sudo ufw enable
```

Use key-only SSH (`PasswordAuthentication no`) and do not forward your SSH agent
to the server.

## 7. Pool payouts

```bash
./target/release/node pool-payout \
  --rpc 127.0.0.1:9332 \
  --data-dir /var/lib/pearlite/chain.redb \
  --min-payout 1000 \
  --pool-fee-bps 100 \
  --fee-address <OPERATOR_ADDRESS_HEX>
```

* Block rewards are locked as `BlockReward` outputs for `CHALLENGE_WINDOW`
  (720 blocks, about 12 hours). A new pool pays nothing until its first rewards
  unlock, and should keep about 12 hours of rewards as float.
* `--pool-fee-bps` is the opt-in pool fee (100 = 1%, 0 disables it). The fee is
  paid to `--fee-address`, which is required when the fee is above 0 and must
  differ from the pool address. Generate it with `wallet keygen` on a separate
  machine; the server only needs the address.
* Give `node pool` the same `--pool-fee-bps` so the explorer's Pool page shows
  the fee miners actually pay. It is display only; without it the page says
  the operator may take a fee.
* Payouts are per block. When the pool finds a block, the server appends the
  shares submitted since the previous block to `chain.pool.shares.rounds.jsonl`.
  Once that block's reward unlocks, the payout splits it among those shares. A
  worker who joins just before old rewards unlock earns nothing from them, and a
  worker who leaves is still paid for the blocks they helped find. If a block
  leaves the chain, its shares are added to the next block that stays.
* Credits below `--min-payout` are held in a pool change output and paid once
  they reach it. The transaction fee is taken from the rewards being paid.
* The ledger in `chain.pool.shares.paid.json` records which rounds are settled,
  what is still owed, and the signed payout until it is mined. Do not delete or
  edit it, or rounds are paid again. While a payout is unmined, a run re-sends
  the same transactions and stops.
* Every input costs about 3.8 KB (ML-DSA-44 public key and signature), so one
  transaction spends at most 20 outputs. A run settles up to 190 blocks in
  chained transactions; the rest wait for the next run. `--fee` is a minimum:
  each transaction's fee is raised to cover 1 nacre per byte of its signed size.
* A pool upgraded from a version without rounds records one combined round for
  every block found before the upgrade, split by the shares counted so far.

Run it hourly from cron, with a lock so runs cannot overlap:

```cron
17 * * * * cd /opt/pearlite && flock -n /tmp/pearlite-payout.lock ./target/release/node pool-payout --data-dir /var/lib/pearlite/chain.redb --min-payout 1000 --pool-fee-bps 100 --fee-address <OPERATOR_ADDRESS_HEX> >> /var/log/pearlite-payout.log 2>&1
```

Until rewards unlock, each run logs `no block rewards have unlocked since the
last payout`. That is expected.

## 8. Upgrades

For a release that keeps the chain:

1. Back up the data directory and keep the previous binaries.
2. Run the new binary's `node verify` against a copy of the chain. It must report
   every block matched.
3. Replace the binaries and restart the service.
4. Check `/health`, `getchainstats` and the service restart count.

For a release that changes consensus, the release notes will say the chain must
be reset. Stop the service, back up the data directory, remove `chain.redb`, and
start the new version. Keys are not affected by a reset.

## 9. Backups

```bash
sudo systemctl stop pearlite-pool
sudo cp -a /var/lib/pearlite /var/lib/pearlite.bak-$(date +%F)
sudo systemctl start pearlite-pool
```

The chain can be re-synced from peers. The pool key, the fee key and the payout
ledger cannot be recovered; back them up offline.

## 10. Monitoring

```bash
curl -s 127.0.0.1:9334/health
curl -s -X POST 127.0.0.1:9334 \
  -d '{"jsonrpc":"2.0","id":1,"method":"getchainstats","params":[]}'
systemctl status pearlite-pool --no-pager
journalctl -u pearlite-pool -n 20 --no-pager
```

Watch `height`, `peer_count` and `mempool_size` in `getchainstats`.

## 11. Resource notes

* An empty block is about 1.4 KiB; chain growth follows block contents.
* Explorer indexes add roughly one to two times the chain size.
* Block gossip uses about 2 MiB per day per peer at 60 s blocks. Gossip sends full
  blocks; there is no compact-block relay yet.
* A verify-only node (`run` without `--mine`) needs no GPU. Without one it
  verifies on the CPU; cap it with `CPUQuota` and `IOSchedulingClass=idle` on a
  shared host (see [TESTNET.md](TESTNET.md)).

## 12. Known limits

* JSON-RPC is unauthenticated. Write methods are loopback-only.
* Peers have no network identifier in their handshake; a node on another
  network fails at the first block instead of at connect time.
* Gossip bandwidth scales with peer count.
* Mining loads the UTXO set once per candidate block.
* Nodes older than the block-locator sync change cannot sync from newer nodes;
  upgrade all nodes of a network together.
