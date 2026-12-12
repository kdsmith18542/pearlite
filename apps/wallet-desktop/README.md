# Pearlite Wallet (desktop)

A native, offline-first desktop wallet for Pearlite (`PRLT`), written in Rust
with `egui`/`eframe`. It opens a normal OS window and draws with the CPU/GPU
backend directly: there is no webview, no WebKit and no browser runtime.

The wallet is a thin shell over the `wallet` crate. Key handling, coin
selection, fee sizing, signing and the job/refund builders are the exact code
the `wallet` CLI runs, so the two cannot drift apart.

## Build and run

This app is deliberately its own Cargo workspace (its `Cargo.toml` declares an
empty `[workspace]`), because a window stack is not part of the protocol
workspace. Run Cargo from this directory:

```bash
cd apps/wallet-desktop
cargo build -j 8 --release
./target/release/pearlite-wallet
```

It depends by path on `crates/utxo`, `crates/wallet` and `crates/consensus`.
On Debian/Ubuntu the GTK 3 development headers (`libgtk-3-dev`) are needed for
the native file dialogs, plus the usual X11/Wayland and OpenGL runtime
libraries for the window.

```bash
cd apps/wallet-desktop
cargo test -j 8            # unit tests: no network, no node, no chain
```

## What it does

Left rail sections, content pane on the right, persistent status strip at the
bottom.

- **Keys**: create an ML-DSA-44 (FIPS 204) key or open an existing key file.
  Saving uses the shared writer: `create_new` (never overwrites), mode `0600`,
  `fsync` on the file and a best-effort `fsync` of the directory. Loading
  refuses a file that is readable by group or others. The address is shown and
  copyable; the seed is never displayed, exported or logged in this version.
- **Overview**: address, spendable and locked balance, recent history (newest
  first), chain network, height and chain id, connection state. Read-only.
- **Send**: recipient (64 hex characters) plus an amount in PRLT typed as an
  exact decimal string (at most 6 decimal places, integer nacre, no floats) and
  a fee in nacre. A review step then lists every spent outpoint with its
  amount, every output, the fee, the total spent and the chain id before an
  explicit "Sign and broadcast". The relay fee floor for the signed size is
  enforced by the shared builder (up to 4 re-select/re-sign rounds, 100 000
  byte limit).
- **Receive**: the address and an optional amount, with a copyable payment
  request.
- **Jobs**: list open job escrows with amount, work units, expiry and whether
  the payload is available; create an escrow (dim, layers, minimum VRAM,
  amount, fee) with the same builder as `wallet submit-job`; refund an expired
  escrow by txid and vout with an optional amount check, using the same builder
  as `wallet refund-job`.
- **Settings** (a window behind the Settings button, not a rail section): read
  endpoint, local write endpoint, P2P port and DNS seeds, a connection test that
  shows height, network, chain id and resolved seed addresses, and a plain
  warning when a configured endpoint is plaintext `http://` to a non-loopback
  host. `https://` read endpoints are supported.
- **Log**: append-only activity for the session, copy and clear. Addresses,
  txids and outcomes only: no key material, seeds or signatures.

A badge in the header shows the node's network whenever it is not mainnet.

## Networking model

- A new install needs no configuration: it opens on the DNS seeds and reads the
  chain through the seed node's published read-only endpoint. Reads
  (`getchainstats`, `getbalance`, `getaddresshistory`, `getutxos`, `getjobs`)
  go through a JSON-RPC client with 10 second timeouts. They prefer a local node
  at `http://127.0.0.1:9332` when one answers, because a local node keeps the
  queries private, and otherwise fall back to the seed endpoint. An endpoint the
  user typed is never silently replaced.
- Broadcasting tries the configured local write endpoint first.
- If that fails, the signed transaction is offered directly to peers over the
  node's line-delimited JSON P2P protocol: connect, read the node's `Hello`,
  send our own `Hello` (height 0 and an all-zero tip, plus the genesis hash and
  network only when the read node reported them), write one `NewTx` line, read
  at most one reply for two seconds, close. Up to four seeds are tried and each
  result is reported. Nothing else is written to a peer.
- Peer discovery is traditional DNS seed lookup. The compiled-in seed defaults
  live in one constant in `src/config.rs` and are overridable in the Network
  screen; entries may be a host or `host:port`. Settings persist to
  `$XDG_CONFIG_HOME/pearlite-wallet/config.json`, falling back to
  `$HOME/.config/pearlite-wallet/config.json`. The settings file contains no
  secrets.
- All network work happens on one background thread; the UI only polls a
  channel, so no frame ever waits on a socket and a dead node cannot freeze the
  window.

## Offline guarantees

- Creating or loading a key, viewing an address, and building a payment request
  all work with no network and no node.
- Balances, history, jobs and broadcasting need a node. When none is reachable
  the app says so plainly and shows no placeholder numbers: it never invents
  balances, history or peers.
- Nothing is signed unless the node reported a chain id, and an all-zero chain
  id is refused, so a node without a committed genesis cannot get a signature.
- Money is `u64` nacre end to end, never floating point. Amount text is parsed
  by the shared integer parser and rejected if it has more than 6 decimal
  places or is zero.

## Security notes

- Secrets come from key files only. No command line, environment variable or
  clipboard path carries a seed, and the seed is never displayed or exported.
- Key files are created `0600` with `create_new` and fsynced. A key file with
  group or other permission bits is refused when loading.
- In-memory seed copies are zeroized; signing is delegated to the `utxo` crate's
  ML-DSA-44 implementation, which signs over the exact spent outputs in input
  order and the node's chain id (`PRLT-SIGN-V3`).
- The log never records secrets. Clipboard use is explicit: only the address,
  a payment request, an escrow/tx id or the log can be copied.
- Plaintext http to a non-loopback host is unencrypted and the Network page
  warns about it; prefer `https://` or a loopback endpoint.
- The app does no UPnP, no port forwarding and no mining. It is a wallet, not a
  node.

## Layout

```
apps/wallet-desktop/
  src/main.rs        window setup (title, size) and eframe entry
  src/app.rs         state, background-event handling, chrome, shared widgets
  src/config.rs      persisted settings and compiled-in seed defaults
  src/model.rs       view models, formatting and integer-only helpers
  src/net.rs         HTTP JSON-RPC client, worker thread, P2P broadcast
  src/theme.rs       paper/ink palette, fonts, widget styling
  src/screens/       keys, overview, send, receive, jobs, network, log
```

## License

Dual `MIT OR Apache-2.0`, matching the rest of the repository.
