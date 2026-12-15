#!/usr/bin/env bash
# Pearlite release builder. Run from the repository root (or any directory).
set -euo pipefail

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

JOBS="${JOBS:-8}"
OUT="${OUT:-dist}"
OUT_ABS="$(realpath -m -- "$OUT")"
case "$OUT_ABS" in
  "/" | "$REPO_ROOT" | "$HOME")
    echo "refusing to use unsafe OUT={$OUT}: resolves to $OUT_ABS" >&2
    exit 2
    ;;
esac
if [[ -z "$OUT" || "$OUT" == "." || "$OUT" == ".." ]]; then
  echo "refusing to use empty or parent OUT={$OUT}" >&2
  exit 2
fi

COMMIT="${COMMIT:-$(git rev-parse --short HEAD)}"
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git log -1 --pretty=%ct)}"
export SOURCE_DATE_EPOCH
DATE="$(python3 -c 'import datetime,os; print(datetime.datetime.fromtimestamp(int(os.environ["SOURCE_DATE_EPOCH"]), datetime.timezone.utc).date())')"
# Select the workspace member by name instead of packages[0]; `--locked` keeps
# dependency resolution pinned so two builds of one commit agree.
VERSION="$(cargo metadata --locked --no-deps --format-version 1 | python3 -c 'import json,sys; packages=json.load(sys.stdin)["packages"]; print(next(p["version"] for p in packages if p["name"] == "node"))')"

# Reproducible build paths: strip the checkout path and Cargo home from
# binaries/debug info, disable incremental state, and pin timestamps.
export CARGO_INCREMENTAL=0
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=$REPO_ROOT=/pearlite --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"

cargo fmt --all -- --check
cargo clippy -j "$JOBS" --locked --workspace --all-targets -- -D warnings
cargo test -j "$JOBS" --locked --workspace -- --test-threads=4
cargo build -j "$JOBS" --locked --release -p node -p wallet

rm -rf -- "$OUT_ABS"
mkdir -p -- "$OUT_ABS"
cp target/release/node "$OUT_ABS/node"
cp target/release/wallet "$OUT_ABS/wallet"
(
  cd "$OUT_ABS"
  sha256sum node wallet > SHA256SUMS
)
{
  echo "Pearlite release"
  echo "version: $VERSION"
  echo "commit:  $COMMIT"
  echo "date:    $DATE"
  echo "epoch:   $SOURCE_DATE_EPOCH"
  echo "rust:    $(rustc --version)"
  echo "cargo:   $(cargo --version)"
  echo "target:  $(rustc -vV | sed -n 's/^host: //p')"
  echo
  echo "Binaries: node, wallet"
  echo "Verify:  cd $OUT && sha256sum -c SHA256SUMS"
} > "$OUT_ABS/RELEASE.txt"

echo "Wrote $OUT/{node,wallet,SHA256SUMS,RELEASE.txt}"
cat "$OUT_ABS/SHA256SUMS"
