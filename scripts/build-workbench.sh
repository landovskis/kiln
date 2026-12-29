#!/usr/bin/env bash
# Builds the Kiln workbench's front end into crates/kiln-workbench/dist (what `[workbench] static_dir` in kiln.toml points at).
set -euo pipefail

cd "$(dirname "$0")/../crates/kiln-workbench"

if ! command -v trunk >/dev/null 2>&1; then
  echo "trunk is not installed; run once: cargo install trunk --locked" >&2
  exit 1
fi

# RUSTUP_TOOLCHAIN, when set, is inherited by trunk and cargo.
trunk build --release
