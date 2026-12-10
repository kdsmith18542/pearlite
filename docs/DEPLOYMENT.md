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
  --data-dir /var/lib/pearlite/chain.redb \
  --p2p 0.0.0.0:9333 --rpc 127.0.0.1:9332 \
  --public-rpc 127.0.0.1:9334 --listen 0.0.0.0:9340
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

Files the node writes next to `--data-dir`:

| File | Contents |
| :--- | :--- |
| `chain.redb` | Chain, UTXO set and explorer indexes |
| `chain.redb.pool.key` | Pool signing key (ML-DSA-44 seed). Keep it mode `600` and back it up offline |
| `chain.pool.shares.json` | Share counts per worker, flushed at most every 5 s |
| `chain.pool.shares.paid.json` | Payout ledger (see section 7) |
| `chain.blobs/` | Content-addressed job payload blobs |

## 5. Reverse proxy and explorer

The node serves a self-contained explorer at `GET /` on the same origin as the
RPC. Proxy only the read-only listener:

```nginx
server {
  listen 80;
  server_name explorer.example.org;

  location / {
    proxy_pass http://127.0.0.1:9334;
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
  }
}
```

Add TLS with your usual tool (for example `certbot --nginx`).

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
* Each payout covers only shares earned since the previous mined payout. The
  ledger in `chain.pool.shares.paid.json` records what was paid and keeps the
  signed payout until it is mined; do not delete it, or old shares are paid
  again. While the previous payout is unmined, a run re-sends that same
  transaction and stops, so the same shares are never paid twice.
* Every input costs about 3.8 KB (ML-DSA-44 public key and signature), so a
  payout spends at most 20 outputs, largest first. Remaining outputs are folded
  into the pool address in batches of 20 by consolidation transactions, so
  later payouts need few inputs. `--fee` is a minimum: each transaction's fee is
  raised to cover 1 nacre per byte of its signed size.

Run it hourly from cron, with a lock so runs cannot overlap:

```cron
17 * * * * cd /opt/pearlite && flock -n /tmp/pearlite-payout.lock ./target/release/node pool-payout --data-dir /var/lib/pearlite/chain.redb --min-payout 1000 --pool-fee-bps 100 --fee-address <OPERATOR_ADDRESS_HEX> >> /var/log/pearlite-payout.log 2>&1
```

Until rewards unlock, each run logs `pool balance 0 does not cover fee`. That is
expected.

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

## 12. Known limits

* JSON-RPC is unauthenticated.
* Gossip bandwidth scales with peer count.
* Mining loads the UTXO set once per candidate block.
* Nodes older than the block-locator sync change cannot sync from newer nodes;
  upgrade all nodes of a network together.
