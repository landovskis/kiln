#!/usr/bin/env bash
# Builds the Treadle GUI front end into treadle-gui/dist (what `static_dir` in treadle-gui.toml points at).
set -euo pipefail

cd "$(dirname "$0")/treadle-gui"

if ! command -v trunk >/dev/null 2>&1; then
  echo "trunk is not installed; run once: cargo install trunk --locked" >&2
  exit 1
fi

# RUSTUP_TOOLCHAIN, when set, is inherited by trunk and cargo.
trunk build --release
