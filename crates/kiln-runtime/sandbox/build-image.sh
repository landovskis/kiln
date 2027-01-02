#!/usr/bin/env bash
# Builds the toolchain image that every sandbox container runs. Docker uses the local image directly.
#
#   build-image.sh <main-checkout> <tag>      e.g. build-image.sh ~/src/cityloom/main kiln-toolchain:3
#
# Bazel's version is read from the main checkout's .bazelversion and Playwright's from its pnpm-lock.yaml, as
# provision.sh checks them. The Dockerfile refuses a Bazel release it has no sha256 of.
set -euo pipefail
if [ "$#" -ne 2 ]; then
    echo "usage: build-image.sh <main-checkout> <tag>" >&2
    exit 64
fi
main="$1"
tag="$2"
here="$(cd "$(dirname "$0")" && pwd)"
bazel="$(tr -d '[:space:]' 2>/dev/null <"$main/.bazelversion" || true)"
case "$bazel" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *)
        echo "build-image.sh: no Bazel version in $main/.bazelversion" >&2
        exit 65
        ;;
esac
playwright="$(awk '/^  playwright-core@[0-9]+[.][0-9]+[.][0-9]+:$/ {sub(/^  playwright-core@/, ""); sub(/:$/, ""); print; exit}' "$main/pnpm-lock.yaml" 2>/dev/null || true)"
case "$playwright" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *)
        echo "build-image.sh: no Playwright version in $main/pnpm-lock.yaml" >&2
        exit 65
        ;;
esac
# Cityloom pins its Linux Chromium and crate hubs for x86_64.
docker build --platform linux/amd64 --build-arg "BAZEL_VERSION=$bazel" --build-arg "PLAYWRIGHT_VERSION=$playwright" -t "$tag" "$here"
echo "built $tag"
