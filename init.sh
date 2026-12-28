#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"

if [[ -x "$ROOT/target/release/dji-desktop" ]]; then
  BIN="$ROOT/target/release/dji-desktop"
elif [[ -x "$ROOT/target/debug/dji-desktop" ]]; then
  BIN="$ROOT/target/debug/dji-desktop"
else
  echo "No hay binario compilado de dji-desktop." >&2
  echo "Compilalo con: (cd \"$ROOT/apps/desktop\" && pnpm tauri build --no-bundle)" >&2
  exit 1
fi

exec "$BIN" "$@"
