#!/usr/bin/env bash
# Builds the toolchain image that every sandbox container runs. Docker uses the local image directly.
#
#   build-image.sh <main-checkout> <tag>      e.g. build-image.sh ~/src/cityloom/main kiln-toolchain:2
#
# The wasm-bindgen version is read from the main checkout's Cargo.lock, Playwright's from its tests/e2e/package-lock.json and
# Rust's from its rust-toolchain.toml if it has one, as provision.sh checks them.
set -euo pipefail
if [ "$#" -ne 2 ]; then
    echo "usage: build-image.sh <main-checkout> <tag>" >&2
    exit 64
fi
main="$1"
tag="$2"
here="$(cd "$(dirname "$0")" && pwd)"
version="$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/[^0-9.]/, "", $0); print; exit }' "$main/Cargo.lock")"
case "$version" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *)
        echo "build-image.sh: no wasm-bindgen version in $main/Cargo.lock" >&2
        exit 65
        ;;
esac
playwright="$(awk '/^ *"node_modules\/playwright-core": \{$/ { getline; gsub(/[^0-9.]/, "", $0); print; exit }' "$main/tests/e2e/package-lock.json")"
case "$playwright" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *)
        echo "build-image.sh: no Playwright version in $main/tests/e2e/package-lock.json" >&2
        exit 65
        ;;
esac
rust=""
if [ -e "$main/rust-toolchain.toml" ]; then
    rust="$(sed -n 's/^channel = "\([^"]*\)".*$/\1/p' "$main/rust-toolchain.toml")"
    if [ -z "$rust" ]; then
        echo "build-image.sh: no channel in $main/rust-toolchain.toml" >&2
        exit 65
    fi
fi
docker build --build-arg "WASM_BINDGEN_VERSION=$version" --build-arg "PLAYWRIGHT_VERSION=$playwright" --build-arg "RUST_VERSION=$rust" -t "$tag" "$here"
echo "built $tag"
