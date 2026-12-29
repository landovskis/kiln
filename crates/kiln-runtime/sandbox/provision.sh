#!/usr/bin/env bash
# Kiln gate/app sandbox provisioning. FIXED and TRUSTED: it is committed in the coordinator, copied into the sandbox
# by Kiln, and run as root during the fetch step (the only time the registries are reachable). It takes one
# argument, the role, and nothing from the cloned branch: every path below is a constant, and the versions come from
# the trusted main checkout mounted read-only, never from the clone.
#
#   provision.sh gate|app
#
# It makes no database: each sandbox that needs one gets its own on the shared Postgres (kiln-postgres), made by Kiln
# before the sandbox starts and handed to the restricted user's commands in their environment.
set -euo pipefail

# Validate the argument before doing anything at all.
if [ "$#" -ne 1 ]; then
    echo "usage: provision.sh gate|app" >&2
    exit 64
fi
ROLE="$1"
case "$ROLE" in
    gate | app) ;;
    *)
        echo "provision.sh: the role must be gate or app" >&2
        exit 64
        ;;
esac

# Fixed locations. Task 9 and 12 create the sandbox with these in-sandbox paths.
MAIN_MOUNT=/opt/kiln/main     # read-only mount of the main checkout: the pinned versions; CI's rules
FACTORY_MOUNT=/opt/kiln/factory # read-only mount of the factory folder, in a gate or app sandbox alone: gate.py runs from it
TILES_MOUNT=/opt/kiln/tiles   # read-only mount of the metro tiles
WORKSPACE_DIR=/work/repo         # the clone of the branch under test

# The clone is branch-controlled and the registries are open while this runs: nothing below may read configuration
# from it. Leave it (bazel and npm look for .bazelrc, tools/bazel and .npmrc from the cwd up)
# and give the tools their configuration and caches under a trusted directory.
cd /
TRUSTED_HOME=/opt/kiln/home
export HOME="$TRUSTED_HOME"
export PLAYWRIGHT_BROWSERS_PATH="${PLAYWRIGHT_BROWSERS_PATH:-/opt/kiln/browsers}"
export npm_config_userconfig="$TRUSTED_HOME/npmrc"
export npm_config_globalconfig="$TRUSTED_HOME/npmrc-global"
export npm_config_cache="$TRUSTED_HOME/npm-cache"
export XDG_CONFIG_HOME="$TRUSTED_HOME/config"

if [ "$(id -u)" -ne 0 ]; then
    echo "provision.sh: must run as root" >&2
    exit 77
fi
for path in "$MAIN_MOUNT/MODULE.bazel" "$MAIN_MOUNT/.bazelversion" "$MAIN_MOUNT/tests/e2e/package-lock.json" "$TILES_MOUNT" "$WORKSPACE_DIR"; do
    if [ ! -e "$path" ]; then
        echo "provision.sh: missing $path" >&2
        exit 66
    fi
done

# A model station's sandbox has no factory folder; one that is mounted holds the gate.
if [ -d "$FACTORY_MOUNT" ] && [ ! -e "$FACTORY_MOUNT/scripts/gate.py" ]; then
    echo "provision.sh: missing $FACTORY_MOUNT/scripts/gate.py" >&2
    exit 66
fi

export DEBIAN_FRONTEND=noninteractive
log() { echo "provision: $*" >&2; }

mkdir -p "$npm_config_cache" "$XDG_CONFIG_HOME"
: >"$npm_config_userconfig"
: >"$npm_config_globalconfig"

# Writes into the clone as root: refuse when the directory, or any directory from the clone root down to it, is a
# symlink or exists as something else, so a branch cannot aim a write elsewhere. $1 is a path below WORKSPACE_DIR.
clone_dir() {
    local rel="${1#"$WORKSPACE_DIR"/}" path="$WORKSPACE_DIR" part
    if [ -L "$WORKSPACE_DIR" ] || [ ! -d "$WORKSPACE_DIR" ]; then
        echo "provision.sh: the workspace is not a plain directory" >&2
        exit 73
    fi
    local IFS=/
    for part in $rel; do
        path="$path/$part"
        if [ -L "$path" ] || { [ -e "$path" ] && [ ! -d "$path" ]; }; then
            echo "provision.sh: refusing $path (a symlink or not a directory)" >&2
            exit 73
        fi
        [ -d "$path" ] || mkdir "$path"
    done
}
# A link to put into the clone: its parents are checked by clone_dir; the link itself may be replaced only if it is one.
clone_link() {
    if [ -e "$2" ] && [ ! -L "$2" ]; then
        echo "provision.sh: refusing $2 (exists and is not a link)" >&2
        exit 73
    fi
    ln -sfn "$1" "$2"
}

# The toolchain is in the image (Dockerfile, build-image.sh): the registries are reachable now only for the fetch that follows,
# so nothing is installed here. A missing tool is a stale image, and the script says so.
log "the image's toolchain"
for tool in bazel just node npm npx python3 git lsof pkill pgrep cargo cargo-mutants; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "provision.sh: $tool is not in the image; build it again (build-image.sh)" >&2
        exit 69
    fi
done
if [ ! -e "$PLAYWRIGHT_BROWSERS_PATH" ]; then
    echo "provision.sh: $PLAYWRIGHT_BROWSERS_PATH is not in the image; build it again (build-image.sh)" >&2
    exit 69
fi
# Another Bazel would not use what the image and main's lock files were made with.
BAZEL_VERSION="$(tr -d '[:space:]' <"$MAIN_MOUNT/.bazelversion")"
if [ -z "$BAZEL_VERSION" ]; then
    echo "provision.sh: no Bazel version in $MAIN_MOUNT/.bazelversion" >&2
    exit 65
fi
if [ "$(cat /opt/kiln/bazel-version 2>/dev/null)" != "$BAZEL_VERSION" ]; then
    echo "provision.sh: the image's Bazel is not the $BAZEL_VERSION that .bazelversion pins; build the image again (build-image.sh)" >&2
    exit 69
fi
# A Playwright starts only its own build of the browser: with another in the image, every browser test fails.
PLAYWRIGHT_VERSION="$(awk '/^ *"node_modules\/playwright-core": \{$/ { getline; gsub(/[^0-9.]/, "", $0); print; exit }' "$MAIN_MOUNT/tests/e2e/package-lock.json")"
if [ -z "$PLAYWRIGHT_VERSION" ]; then
    echo "provision.sh: no Playwright version in $MAIN_MOUNT/tests/e2e/package-lock.json" >&2
    exit 65
fi
if [ "$(cat /opt/kiln/playwright-version 2>/dev/null)" != "$PLAYWRIGHT_VERSION" ]; then
    echo "provision.sh: the image's browser is not the one of Playwright $PLAYWRIGHT_VERSION that tests/e2e/package-lock.json pins; build the image again (build-image.sh)" >&2
    exit 69
fi
log "trusted inputs: the tiles (gate.py runs in place from $FACTORY_MOUNT, next to the scripts it imports)"
clone_dir "$WORKSPACE_DIR/web/data"
clone_link "$TILES_MOUNT" "$WORKSPACE_DIR/web/data/metro"

# The gates need these on PATH for the restricted user; a missing one fails here, not in the middle of a gate.
log "checking the tools the gates run"
for tool in just git python3 lsof node npm; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "provision.sh: $tool is not installed" >&2
        exit 69
    fi
done
if ! python3 -c 'import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)'; then
    echo "provision.sh: python3 is older than 3.11 ($(python3 --version 2>&1)); gate.py needs 3.11 or newer" >&2
    exit 69
fi
