#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "== FreeSync Windows/macOS acceptance preparation =="
if command -v cargo >/dev/null 2>&1; then
  CARGO_BIN="$(command -v cargo)"
elif [ -x "$HOME/.cargo/bin/cargo" ]; then
  CARGO_BIN="$HOME/.cargo/bin/cargo"
else
  echo "cargo was not found in PATH or ~/.cargo/bin" >&2
  exit 1
fi
BUILD_ID="${FREESYNC_BUILD_ID:-$(date -u +%Y%m%d-%H%M%S)}"
EVIDENCE_DIR="${FREESYNC_EVIDENCE_DIR:-$ROOT_DIR/dist/acceptance-$BUILD_ID}"
mkdir -p "$EVIDENCE_DIR"

run_logged() {
  local name="$1"
  shift
  echo "-- $name --"
  "$@" 2>&1 | tee "$EVIDENCE_DIR/$name.log"
}

run_logged fmt "$CARGO_BIN" fmt --all -- --check
run_logged check "$CARGO_BIN" check --workspace
run_logged test "$CARGO_BIN" test --workspace
run_logged clippy "$CARGO_BIN" clippy --workspace --all-targets -- -D warnings
run_logged build "$CARGO_BIN" build --workspace --release

{
  echo "FreeSync Windows/macOS acceptance preparation"
  echo "build_id=$BUILD_ID"
  echo "evidence_dir=$EVIDENCE_DIR"
  echo "status=automated checks passed"
} | tee "$EVIDENCE_DIR/summary.txt"

echo
echo "Build checks passed. Start the daemon with:"
echo "  ./target/release/freesyncd"
echo "Then follow docs/windows-macos-acceptance.md for pairing and dual-device checks."
echo "Evidence: $EVIDENCE_DIR"
