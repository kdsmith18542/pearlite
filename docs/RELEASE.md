# Release & Launch Checklist

## 1. Build a release

```bash
chmod +x scripts/release.sh
JOBS=8 scripts/release.sh
```

The script runs fmt, clippy, the full locked test suite, builds `node` and
`wallet` with `--locked`, and writes:

```text
dist/node
dist/wallet
dist/SHA256SUMS
dist/RELEASE.txt
```

Verify the checksums with `cd dist && sha256sum -c SHA256SUMS`. `dist/` is
git-ignored; upload the binaries and checksums to the release page.

## 2. Reproducibility

- `Cargo.lock` is tracked and every Cargo command uses `--locked`.
- The CUDA feature is optional; the default build uses the portable WGSL kernel.
- Record the exact Rust version and target triple from `RELEASE.txt`.
- For a CUDA release, set `PEARLITE_CUDA_ARCH=sm_61` (Pascal floor) or the
  intended architecture, and publish separate checksums per build. Set
  `PEARLITE_NVCC` to the exact compiler path if more than one toolkit is
  installed: the build records the compiler version it used (and prints it as a
  cargo warning), so a release can be tied to a toolkit.

## 3. Public testnet gate

- [ ] Independent audit complete; findings fixed or accepted in writing.
- [ ] Genesis timestamp set to the announced launch time.
- [ ] `node verify` passes on a fresh chain built from the frozen genesis.
- [ ] Reorg, restart and pool-restart drills repeated (`docs/DRILLS.md`).
- [ ] Multi-vendor GPU matrix run (Pascal/RTX/RDNA/Arc/Metal).
- [ ] Seed nodes, DNS, TLS certificate, explorer link.
- [ ] Release binaries + SHA-256 checksums published before launch.

## 4. Mainnet gate

- [ ] Testnet ran for the agreed soak period with no consensus split.
- [ ] Pool payout lag (720 blocks) confirmed with real payouts.
- [ ] Genesis parameters frozen in `docs/GENESIS.md`.
- [ ] 0% premine / 0% VC allocation verified from the genesis coinbase.
- [ ] Incident/rollback runbook agreed with operators.

## 5. What this repository cannot complete

The audit, multi-vendor testnet, and mainnet launch require independent
reviewers, external hardware and operators. The code and documents above are the
repository side of those gates.
