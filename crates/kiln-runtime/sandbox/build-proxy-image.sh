#!/usr/bin/env bash
# Builds the credential proxy's image from the commit checked out in the repository this script sits in, and tags it
# kiln-proxy:<short commit>, the version the daemon built from the same commit expects. Prints the tag.
#
#   build-proxy-image.sh [--allow-dirty]
#
# The build context is that commit's tracked Cargo.toml, Cargo.lock and crates/ (git archive), so the image never holds
# uncommitted changes, build output or untracked folders. A tree with uncommitted changes is refused all the same, since
# the tag would then name a commit other than the one being worked on; --allow-dirty builds the commit regardless.
set -euo pipefail
allow_dirty=0
case "${1-}" in
    "") ;;
    --allow-dirty) allow_dirty=1 ;;
    *)
        echo "usage: build-proxy-image.sh [--allow-dirty]" >&2
        exit 64
        ;;
esac
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(git -C "$here" rev-parse --show-toplevel)"
if [ "$allow_dirty" -eq 0 ] && [ -n "$(git -C "$repo" status --porcelain --untracked-files=no)" ]; then
    echo "build-proxy-image.sh: $repo has uncommitted changes; commit them, or pass --allow-dirty to build HEAD as committed" >&2
    exit 65
fi
commit="$(git -C "$repo" rev-parse --short HEAD)"
tag="kiln-proxy:$commit"
git -C "$repo" archive --format=tar HEAD Cargo.toml Cargo.lock crates \
    | docker build --build-arg "KILN_COMMIT=$commit" -f crates/kiln-runtime/sandbox/proxy.Dockerfile -t "$tag" - >&2
echo "$tag"
