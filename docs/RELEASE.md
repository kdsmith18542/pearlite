# Building a Release

## 1. Build

Run the release script from the repository root:

```bash
JOBS=8 scripts/release.sh
```

It runs the format, lint and test checks, builds `node` and `wallet` with the
locked dependencies, and writes:

| File | Contents |
| :--- | :--- |
| `dist/node`, `dist/wallet` | Release binaries |
| `dist/SHA256SUMS` | Checksums |
| `dist/RELEASE.txt` | Version, commit, date, Rust version and target |

The script replaces the `dist/` directory on every run. It needs Python 3 in
addition to the build tools listed in the [README](../README.md#quickstart).

## 2. Verify and publish

```bash
cd dist && sha256sum -c SHA256SUMS
```

Upload the binaries, `SHA256SUMS` and `RELEASE.txt` to the release page. To
reproduce a build, use the commit, Rust version and target listed in
`RELEASE.txt`.

## 3. Reproducibility

- `Cargo.lock` is tracked and every Cargo command uses `--locked`; dependency
  metadata is read with `cargo metadata --locked --no-deps`.
- `rust-toolchain.toml` pins Rust 1.100.1 with `rustfmt` and `clippy`.
- `scripts/release.sh` sets `SOURCE_DATE_EPOCH` from the commit (or the caller),
  disables incremental compilation, and applies `--remap-path-prefix` for the
  checkout and Cargo home. `RELEASE.txt` also records the epoch, Cargo version
  and selected `node` package version.
- `OUT` is validated before `rm -rf --`: empty, parent/root and repository-root
  targets are refused.
- `.github/workflows/release.yml` runs the same script on a manual or tag
  dispatch, verifies `SHA256SUMS`, uploads `dist/` and emits a SLSA build
  provenance attestation for both binaries.

## 4. CUDA builds

The script builds the default backend, which needs no CUDA toolkit. To build with
CUDA:

```bash
PEARLITE_CUDA_ARCH=sm_61 cargo build -j 8 --locked --release -p node --features cuda
```

| Variable | Purpose |
| :--- | :--- |
| `PEARLITE_CUDA_ARCH` | Target GPU architecture (default `sm_61`, Pascal) |
| `PEARLITE_NVCC` | Path to a specific `nvcc`, if more than one toolkit is installed |

The build prints the compiler version it used. Publish CUDA binaries with their own
checksums, and state the architecture and toolkit version.

See [LAUNCH_CHECKLIST.md](LAUNCH_CHECKLIST.md) for the steps before the testnet
announcement and mainnet launch.
