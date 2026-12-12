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

The node serves the whole front end from the same origin as the RPC, and the same
files in `web/` can be served by the reverse proxy instead. Both layouts work:
the pages use relative asset paths, so the browser asks for `/site.css` at the
site root and `/explorer/site.css` under the proxy, and the node answers either.

Routes the node serves:

| Method | Path | Content |
| :--- | :--- | :--- |
| GET | `/`, `/index.html`, `/explorer` | Explorer (a proxy maps `/explorer/` here) |
| GET | `/home` | Homepage, for running the node without a proxy |
| GET | `/site.css`, `/home.js`, `/explorer.js` | The pages' assets |
| GET | `/health` | `{"ok":true}` |
| POST | `/`, `/rpc`, `/home`, `/explorer` | JSON-RPC |

Every response carries `Content-Security-Policy` (the pages contain no inline
script or style), `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`,
`Referrer-Policy: no-referrer` and a `Cache-Control` policy (`no-store` for RPC).
Static files are sent with an `ETag`, so a browser revalidates them instead of
downloading them again.

### 5.1 Static homepage plus proxied explorer

```nginx
server {
  listen 80;
  server_name example.org;
  root /var/www/pearlite;     # a copy of the repository's web/ directory

  # These hold for the static homepage and for the proxied pages alike.
  add_header Content-Security-Policy "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'" always;
  add_header X-Content-Type-Options "nosniff" always;
  add_header X-Frame-Options "DENY" always;
  add_header Referrer-Policy "no-referrer" always;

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

Copy the homepage after each update with `sudo cp -r web/. /var/www/pearlite/`.
The explorer's own assets are fetched through the `/explorer/` prefix and answered
by the node, so only the homepage needs copying.

### 5.2 The node serves everything

With no static directory, proxy every path to the read-only listener:

```nginx
location / {
  proxy_pass http://127.0.0.1:9334;
  proxy_set_header Host $host;
  proxy_set_header X-Real-IP $remote_addr;
}
```

The site is then at `/`, the explorer at `/explorer/` and the homepage at `/home`.
Add the same security headers when the proxy terminates TLS.

Add TLS with your usual tool (for example `certbot --nginx`). Once renewal works,
add `add_header Strict-Transport-Security "max-age=31536000" always;`.

The node sends its own `Connection: close` and keeps no session state, so a proxy
does not need a keepalive upstream.

### 5.3 Explorer views

Views are hash routes, so they can be linked, bookmarked and reloaded without
server rules: `/explorer/#/block/<height>`, `#/tx/<txid>`, `#/address/<address>`,
`#/blocks/<top>`, `#/pool` and `#/worker/<address>`. Old `#pool` links redirect
to `#/pool`.

On a `node pool` server the Pool view shows pool statistics from `getpoolstats`,
the connect command with the pool port, the payout rules, recent pool blocks with
their unlock heights, and a lookup by payout address (`getpoolworker`). Both RPCs
are read-only and expose share counts by payout address only, never connection
details.

The explorer uses two extra read-only methods: `getblockheader`, a compact header
for the block list so a page of blocks does not transfer every transaction, and
`getblockbyhash` for the search box.

RPC access rules:

* The read-only listener (`--public-rpc`) refuses every write method, so a proxy
  cannot relay writes.
* The write listener (`--rpc`) accepts writes only from loopback clients that send
  no browser `Origin` header, and the node refuses to start a write listener that
  is bound to anything but a loopback address.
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

### UPnP (optional)

`node run` and `node pool` accept `--upnp`, which is off by default. When it is
set, the node asks the router's UPnP Internet Gateway Device to forward the P2P
TCP port, renews the lease while it runs and removes the mapping when it exits.
Only that port is mapped: the JSON-RPC, read-only RPC, explorer and Stratum
listeners are never exposed. The P2P listener must also accept connections from
the LAN, so it cannot stay on its loopback default; a loopback listener is
skipped.

This helps only on a host behind a router that offers UPnP, and it is not a
substitute for a firewall, because the forwarded port is open to the internet.
Do not enable it when the host has a public interface or when the port is already
forwarded, and leave it off when the router has no gateway device.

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
* The P2P handshake carries the network name and genesis hash, so a peer on
  another network is dropped at connect time rather than at the first block.
* Gossip bandwidth scales with peer count.
* Building a block template copies the UTXO set once per candidate block.
* Nodes older than the block-locator sync change cannot sync from newer nodes;
  upgrade all nodes of a network together.
