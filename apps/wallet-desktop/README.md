# Pearlite Desktop Wallet

A native desktop wallet for Pearlite (`PRLT`), written in Rust with `egui`. Keys stay
on your machine, transactions are signed locally, and there is no browser engine. It
uses the same `wallet` library as the command-line wallet.

Pearlite is pre-launch and unaudited. Do not use it to hold value.

## Build and run

The app is a separate Cargo workspace, so run Cargo from this directory:

```bash
cd apps/wallet-desktop
cargo build -j 8 --release
./target/release/pearlite-wallet
```

You need the build tools listed in the [main README](../../README.md#quickstart). On
Debian or Ubuntu, also install the GTK 3 development headers (`libgtk-3-dev`) for the
file dialogs. The window also needs the usual X11 or Wayland and OpenGL libraries.

Run the tests, which need no network or node, with `cargo test -j 8`.

## Features

| Page | What it does |
| :--- | :--- |
| **Keys** | Create an ML-DSA-44 key or open an existing key file. Shows the address, never the secret seed |
| **Overview** | Address, spendable and locked balance, recent history and chain status |
| **Send** | Send PRLT. A review step lists every input, output and fee before you sign |
| **Receive** | Your address and an optional payment request to copy |
| **Jobs** | List open compute jobs, create one, or refund an expired one |
| **Log** | Activity in this session. Contains no keys or signatures |

Amounts are entered in PRLT with up to 6 decimal places, and fees in nacre
(1 PRLT = 1,000,000 nacre). A badge shows the network whenever it is not mainnet.

## Network settings

The wallet works without configuration. Open **Settings** to change the endpoints or
seeds, or to test the connection.

| Setting | Default | Used for |
| :--- | :--- | :--- |
| Read endpoint | The public endpoint of a seed node | Balances, history, jobs and chain status |
| Write endpoint | A local node at `http://127.0.0.1:9332` | Broadcasting transactions |
| P2P port | `9333` | Seeds listed without a port |
| DNS seeds | The project's seed nodes | Broadcasting when no local node answers |

* **Privacy.** With the default read endpoint, the seed node sees the addresses you
  look up. To keep queries private, run your own node and set the read endpoint to
  `http://127.0.0.1:9332`. If no local node answers at that address, the wallet uses
  the public endpoint. Any other endpoint you enter is never replaced.
* **Broadcasting.** The wallet tries the write endpoint first, then sends the signed
  transaction to up to four seeds directly.
* **Compute jobs.** A job's data can only be submitted through a node's write
  endpoint. If a new job is broadcast through a seed, miners cannot claim it until
  its data reaches a node, and the wallet tells you so.
* **Encryption.** `https://` is supported for the read endpoint. The wallet warns you
  if an endpoint uses plain `http://` to another machine.

Settings are saved in `$XDG_CONFIG_HOME/pearlite-wallet/config.json`, or
`~/.config/pearlite-wallet/config.json` if that variable is not set. The file contains
no secrets.

## Security

* **Back up your key file.** The wallet cannot show or recover the seed.
* Key files are created with owner-only permissions (`0600`) and are never
  overwritten. A file that other users can read is refused.
* Every signature covers the exact amounts being spent and the chain id. The wallet
  does not sign until a node has reported a chain id.
* Creating or opening a key and viewing your address work offline. Balances, history,
  jobs and sending need a node.

## Source layout

| File | Contents |
| :--- | :--- |
| `src/main.rs` | Window setup and entry point |
| `src/app.rs` | Application state and shared widgets |
| `src/config.rs` | Saved settings and default endpoints |
| `src/model.rs` | View models and formatting |
| `src/net.rs` | JSON-RPC client, background worker and P2P broadcast |
| `src/theme.rs` | Colors, fonts and styles |
| `src/screens/` | One file per page, plus settings |

## License

Dual-licensed under MIT or Apache-2.0, like the rest of the repository.
