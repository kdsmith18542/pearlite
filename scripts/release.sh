#!/usr/bin/env bash
# Pearlite release builder. Run from the repository root.
set -euo pipefail

JOBS="${JOBS:-8}"
OUT="${OUT:-dist}"
DATE="$(date -u +%Y-%m-%d)"
COMMIT="$(git rev-parse --short HEAD)"
VERSION="$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["packages"][0]["version"])')"

cargo fmt --all -- --check
cargo clippy -j "$JOBS" --locked --workspace --all-targets -- -D warnings
cargo test -j "$JOBS" --locked --workspace
cargo build -j "$JOBS" --locked --release -p node -p wallet

rm -rf "$OUT"
mkdir -p "$OUT"
cp target/release/node "$OUT/node"
cp target/release/wallet "$OUT/wallet"
(
  cd "$OUT"
  sha256sum node wallet > SHA256SUMS
)
{
  echo "Pearlite release"
  echo "version: $VERSION"
  echo "commit:  $COMMIT"
  echo "date:    $DATE"
  echo "rust:    $(rustc --version)"
  echo "target:  $(rustc -vV | sed -n 's/^host: //p')"
  echo
  echo "Binaries: node, wallet"
  echo "Verify:  cd $OUT && sha256sum -c SHA256SUMS"
} > "$OUT/RELEASE.txt"

echo "Wrote $OUT/{node,wallet,SHA256SUMS,RELEASE.txt}"
cat "$OUT/SHA256SUMS"
