# Running a Pearlite Pool and Explorer

This guide sets up one server that runs a pool, a block explorer and a peer-to-peer
node in a single `node pool` process. GPU miners connect from their own machines
with `node pool-mine`.

Pearlite is pre-launch and unaudited. Run it on the testnet only.

## 1. Requirements

| Resource | Minimum | Notes |
| :--- | :--- | :--- |
| CPU | 2 vCPU | Verifying a block takes about 262,000 multiply-adds |
| RAM | 2 GiB | The node uses about 150 MiB under pool load |
| Disk | 40 GB SSD | Chain plus explorer indexes |
| GPU | None | The server only verifies; miners use their own GPUs |

The commands below are for Debian or Ubuntu.

## 2. Architecture

One process serves P2P, JSON-RPC, the pool and the explorer. It locks the chain
database, so no other process can open the same data directory while it runs.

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

sudo install -d -o "$USER" /opt/pearlite
git clone https://github.com/kdsmith18542/pearlite /opt/pearlite
cd /opt/pearlite
cargo build -j 4 --locked --release -p node -p wallet
```

To build release binaries with checksums instead, see [RELEASE.md](RELEASE.md).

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

To join an existing network, add `--peers <SEED_HOST>:<SEED_PORT>` to `ExecStart`.

The explorer shows a testnet badge on every page. A node refuses to start on a data
directory that belongs to another network, or whose parent directory is missing.

Files the node writes next to `--data-dir`:

| File | Contents |
| :--- | :--- |
| `chain.redb` | Chain, UTXO set and explorer indexes |
| `chain.redb.pool.key` | Pool signing key (ML-DSA-44 seed). Keep it mode `600` and back it up offline |
| `chain.pool.shares.json` | Share counts per worker, flushed at most every 5 s |
| `chain.pool.shares.rounds.jsonl` | One line per block the pool found, with the shares that earned it |
| `chain.pool.shares.paid.json` | Payout ledger (see section 7) |
| `chain.blobs/` | Content-addressed job payload blobs |
| `chain.mempool.json` | Pending transactions, reloaded at startup |

## 5. Reverse proxy and explorer

The node serves the homepage and the explorer itself. A reverse proxy can either
serve the homepage from a copy of `web/` (section 5.1) or forward everything to the
node (section 5.2).

Routes the node serves:

| Method | Path | Content |
| :--- | :--- | :--- |
| GET | `/`, `/index.html`, `/explorer` | Explorer (a proxy maps `/explorer/` here) |
| GET | `/home` | Homepage, for running the node without a proxy |
| GET | `/site.css`, `/home.js`, `/explorer.js` | The pages' assets |
| GET | `/health` | `{"ok":true}` |
| GET | `/robots.txt` | Allows all crawlers |
| POST | `/`, `/rpc`, `/home`, `/explorer` | JSON-RPC |

Every response carries a strict `Content-Security-Policy` and the
`X-Content-Type-Options`, `X-Frame-Options` and `Referrer-Policy` headers. RPC
replies are never cached. Scripts and stylesheets are cached for 10 minutes, and
all static files carry an `ETag`.

### 5.1 Static homepage plus proxied explorer

```nginx
server {
  listen 80;
  server_name example.org;
  root /var/www/pearlite;     # a copy of the repository's web/ directory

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

Copy the homepage after each update: `sudo cp -r web/. /var/www/pearlite/`. The node
serves the explorer's own files.

### 5.2 The node serves everything

With no static directory, proxy every path to the read-only listener:

```nginx
location / {
  proxy_pass http://127.0.0.1:9334;
  proxy_set_header Host $host;
  proxy_set_header X-Real-IP $remote_addr;
}
```

The explorer is then at `/` and `/explorer`, and the homepage at `/home`. The node
sends the security headers itself.

### 5.3 TLS

Add TLS with your usual tool, for example `certbot --nginx`. Once renewal works, add
`add_header Strict-Transport-Security "max-age=31536000" always;`.

### 5.4 Explorer pages

Pages can be linked directly, for example under `/explorer/`:

| Link | Page |
| :--- | :--- |
| `#/blocks/<height>` | Block list, from the given height down |
| `#/block/<height>` | Block |
| `#/tx/<txid>` | Transaction |
| `#/address/<address>` | Address balance and history |
| `#/pool` | Pool statistics, connect command and payout rules |
| `#/worker/<address>` | Pool shares and payouts for one address |

The pool pages show share counts by payout address. They never expose workers'
connection details.

### 5.5 RPC access

JSON-RPC has no authentication:

* `--public-rpc` refuses every write method. This is the only listener to expose
  through a proxy.
* `--rpc` accepts writes, but only from local clients and never from a browser. The
  node refuses to start if this address is not a loopback address.

## 6. Firewall

```bash
sudo ufw default deny incoming
sudo ufw allow 22/tcp
sudo ufw allow 80,443/tcp
sudo ufw allow 9333/tcp
sudo ufw allow 9340/tcp
sudo ufw enable
```

Allow SSH logins with keys only (`PasswordAuthentication no`).

### UPnP (optional)

On a home network, `node run` and `node pool` can ask the router to forward the P2P
port. Pass `--upnp` and bind P2P to the LAN, for example `--p2p 0.0.0.0:9333`. The
node renews the mapping while it runs and removes it on exit. No other port is
mapped.

The forwarded port is open to the internet, so keep a firewall on the host. UPnP is
not needed on a server with a public address or when the port is already forwarded.

## 7. Pool payouts

Generate the fee key with `wallet keygen` on a separate machine; the server needs
only its address. Then run payouts on the server:

```bash
sudo ./target/release/node pool-payout \
  --rpc 127.0.0.1:9332 \
  --data-dir /var/lib/pearlite/chain.redb \
  --min-payout 1000 \
  --pool-fee-bps 100 \
  --fee-address <OPERATOR_ADDRESS_HEX>
```

**Timing.** Block rewards unlock after 720 blocks, about 12 hours, so a new pool pays
nothing until then. A run with nothing to pay prints
`no block rewards have unlocked since the last payout`.

**Who is paid.** When the pool finds a block, it records the shares submitted since
its previous block. Once that block's reward unlocks, it is split among those
shares. If a block is orphaned, its shares count toward the pool's next block.

**Fees and minimums**

| Option | Meaning |
| :--- | :--- |
| `--pool-fee-bps` | Pool fee in basis points (default 100, or 1%; 0 disables it) |
| `--fee-address` | Address that receives the pool fee. Required when the fee is above 0; must not be the pool's own address |
| `--min-payout` | Smallest payment, in nacre. Smaller credits are carried over until they reach it |
| `--fee` | Minimum transaction fee, in nacre. It is raised to 1 nacre per byte when needed and taken from the rewards |

Pass the same `--pool-fee-bps` to `node pool`. There it only sets the fee shown on
the Pool page.

**Limits.** A run settles up to 190 block rewards; the rest wait for the next run.

**Payout ledger.** `chain.pool.shares.paid.json` records what has been settled, what is
still owed and any payout not yet mined. **Do not edit or delete it**, or blocks will
be paid again. If the previous payout is not mined yet, a run re-sends it and stops.

**Schedule.** Run the command every hour as root, for example with cron or a systemd
timer. Wrap it in `flock -n <LOCK_FILE>` so that runs cannot overlap.

## 8. Upgrades

For a release that keeps the chain:

1. Back up the data directory (section 9) and keep the previous binaries.
2. Run the new binary's `node verify` on the backup. Every block must match.
3. Replace the binaries and restart the service.
4. Check `/health`, `getchainstats` and the service restart count.

For a release that resets the chain, stop the service, back up the data directory and
start the new version with an empty data directory. To keep the pool's address, copy
`chain.redb.pool.key` into it first.

## 9. Backups

```bash
sudo systemctl stop pearlite-pool
sudo cp -a /var/lib/pearlite /var/lib/pearlite.bak-$(date +%F)
sudo systemctl start pearlite-pool
```

The chain can be synced again from peers. The pool key, the fee key, the rounds file
and the payout ledger cannot be recovered, so keep offline backups of them.

## 10. Monitoring

```bash
curl -s 127.0.0.1:9334/health
curl -s -X POST 127.0.0.1:9334 \
  -d '{"jsonrpc":"2.0","id":1,"method":"getchainstats","params":[]}'
systemctl status pearlite-pool --no-pager
journalctl -u pearlite-pool -n 20 --no-pager
```

Watch `height`, `peer_count` and `mempool_size` in `getchainstats`.

## 11. Limits and resource use

* An empty block is about 1.4 KiB. Explorer indexes add roughly one to two times the
  chain size.
* Block gossip uses about 2 MiB per day per peer with empty blocks. Peers send full
  blocks.
* The pool serves up to 128 connections at once, at most 32 from one address.
* Each RPC listener serves up to 128 connections at once.
* Building a block template copies the UTXO set in memory.
* Upgrade all nodes of a network together, so that they stay compatible.
