#!/usr/bin/env bash
# Builds the toolchain image and loads it into sbx's image store, so `[implement.gate_sandbox] template` can name it.
#
#   build-image.sh <main-checkout> <tag>      e.g. build-image.sh ~/src/cityloom/main treadle-toolchain:1
#
# The wasm-bindgen version is read from the main checkout's Cargo.lock, as provision.sh checks it.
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
docker build --build-arg "WASM_BINDGEN_VERSION=$version" -t "$tag" "$here"
tar="$(mktemp -d)/image.tar"
trap 'rm -rf "$(dirname "$tar")"' EXIT
docker save -o "$tar" "$tag"
sbx template load "$tar"
echo "loaded $tag"
