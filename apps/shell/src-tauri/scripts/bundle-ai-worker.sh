#!/usr/bin/env bash
# bundle-ai-worker.sh — copy the compiled ai-worker binary next to the main
# executable so Tauri's app bundle includes it.
#
# Run this before `cargo tauri build` in CI:
#   ./apps/shell/src-tauri/scripts/bundle-ai-worker.sh
#
# The main executable and ai-worker both land in target/{profile}/.
# On macOS, Tauri copies all binaries from that dir into Contents/MacOS/,
# so worker_bin_path() in ai_local.rs finds it via current_exe().parent().

set -euo pipefail

PROFILE="${1:-release}"
TARGET_DIR="$(dirname "$0")/../target/${PROFILE}"
WORKER="${TARGET_DIR}/ai-worker"

if [[ ! -f "$WORKER" ]]; then
  echo "error: $WORKER not found — run 'cargo build --${PROFILE}' first" >&2
  exit 1
fi

TRIPLE=$(rustc -vV | sed -n 's/host: //p')
BINARIES_DIR="$(dirname "$0")/../binaries"
mkdir -p "$BINARIES_DIR"

DEST="${BINARIES_DIR}/ai-worker-${TRIPLE}"
cp "$WORKER" "$DEST"
echo "copied $WORKER -> $DEST"
