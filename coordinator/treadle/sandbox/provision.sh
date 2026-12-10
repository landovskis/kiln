#!/usr/bin/env bash
# Treadle gate/app sandbox provisioning. FIXED and TRUSTED: it is committed in the coordinator, copied into the sandbox
# by Treadle, and run as root during the fetch step (the only time the registries are reachable). It takes one
# argument, the role, and nothing from the cloned branch: every path below is a constant, and the versions come from
# the trusted main checkout mounted read-only, never from the clone.
#
#   provision.sh gate|app
#
# The last line printed on success is `DATABASE_URL=...` (a Unix socket, a non-superuser role, no password).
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
MAIN_MOUNT=/opt/treadle/main     # read-only mount of the main checkout: Cargo.lock; gate.py runs from it
TILES_MOUNT=/opt/treadle/tiles   # read-only mount of the metro tiles
WORKSPACE_DIR=/work/repo         # the clone of the branch under test
TOOLS_DIR=/opt/treadle/tools     # cargo-mutants and wasm-bindgen are installed here
PG_SOCKET_DIR=/run/treadle-pg
PG_DATA_DIR=/var/lib/treadle-pg
PG_DATABASE=cityloom
PG_ROLE="treadle_${ROLE}"
MUTANTS_VERSION=27.1.0           # as gate.py pins it (MUTANTS_VERSION)

# The clone is branch-controlled and the registries are open while this runs: nothing below may read configuration
# from it. Leave it (cargo, rustup and npm look for .cargo/config.toml, rust-toolchain.toml and .npmrc from the cwd up)
# and give the tools their configuration and caches under a trusted directory.
cd /
TRUSTED_HOME=/opt/treadle/home
export HOME="$TRUSTED_HOME"
export CARGO_HOME="$TRUSTED_HOME/cargo"
export RUSTUP_HOME="${RUSTUP_HOME:-/root/.rustup}"
export npm_config_userconfig="$TRUSTED_HOME/npmrc"
export npm_config_globalconfig="$TRUSTED_HOME/npmrc-global"
export npm_config_cache="$TRUSTED_HOME/npm-cache"
export XDG_CONFIG_HOME="$TRUSTED_HOME/config"

if [ "$(id -u)" -ne 0 ]; then
    echo "provision.sh: must run as root" >&2
    exit 77
fi
for path in "$MAIN_MOUNT/Cargo.lock" "$MAIN_MOUNT/.claude/factory/gate.py" "$TILES_MOUNT" "$WORKSPACE_DIR"; do
    if [ ! -e "$path" ]; then
        echo "provision.sh: missing $path" >&2
        exit 66
    fi
done

export DEBIAN_FRONTEND=noninteractive
log() { echo "provision: $*" >&2; }

mkdir -p "$CARGO_HOME" "$npm_config_cache" "$XDG_CONFIG_HOME"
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

log "system packages"
apt-get update -qq >&2
apt-get install -y -qq --no-install-recommends nodejs npm postgresql postgresql-client ca-certificates curl git python3 lsof >&2

# The toolchain Treadle pins the fetch to (RUSTUP_TOOLCHAIN in gate_sandbox.rs), so a branch cannot choose one.
log "Rust toolchain"
TOOLCHAIN=stable
rustup toolchain install "$TOOLCHAIN" --profile minimal --component rustfmt --component clippy --target wasm32-unknown-unknown >&2
rustup default "$TOOLCHAIN" >&2

log "wasm-bindgen at the version the main checkout's Cargo.lock pins"
WASM_BINDGEN_VERSION="$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/[^0-9.]/, "", $0); print; exit }' "$MAIN_MOUNT/Cargo.lock")"
case "$WASM_BINDGEN_VERSION" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *)
        echo "provision.sh: no wasm-bindgen version in Cargo.lock" >&2
        exit 65
        ;;
esac
mkdir -p "$TOOLS_DIR"
cargo install wasm-bindgen-cli --version "$WASM_BINDGEN_VERSION" --locked --root "$TOOLS_DIR" >&2

if [ "$ROLE" = gate ]; then
    log "cargo-mutants $MUTANTS_VERSION"
    cargo install cargo-mutants --version "$MUTANTS_VERSION" --locked --root "$TOOLS_DIR" >&2
    # gate.py looks for cargo-mutants in .tools/bin of the checkout; point it at the installed one.
    clone_dir "$WORKSPACE_DIR/.tools"
    clone_link "$TOOLS_DIR/bin" "$WORKSPACE_DIR/.tools/bin"
fi
ln -sf "$TOOLS_DIR/bin/wasm-bindgen" /usr/local/bin/wasm-bindgen

# The gates and the app run `just` (not in apt everywhere): the latest release, built as the tools above are.
log "just"
cargo install just --locked --root "$TOOLS_DIR" >&2
ln -sf "$TOOLS_DIR/bin/just" /usr/local/bin/just

log "Chromium for Playwright"
PLAYWRIGHT_BROWSERS_PATH=/opt/treadle/browsers npx --yes playwright@latest install --with-deps chromium >&2
chmod -R a+rX /opt/treadle/browsers

log "trusted inputs: the tiles (gate.py runs in place from $MAIN_MOUNT, next to the scripts it imports)"
clone_dir "$WORKSPACE_DIR/web/data"
clone_link "$TILES_MOUNT" "$WORKSPACE_DIR/web/data/metro"

log "Postgres on a Unix socket"
PG_BIN="$(ls -d /usr/lib/postgresql/*/bin | sort -V | tail -n 1)"
install -d -m 0755 -o postgres -g postgres "$PG_DATA_DIR"
install -d -m 0777 -o postgres -g postgres "$PG_SOCKET_DIR"
if [ ! -s "$PG_DATA_DIR/PG_VERSION" ]; then
    runuser -u postgres -- "$PG_BIN/initdb" -D "$PG_DATA_DIR" --auth-local=peer >&2
fi
{
    echo "local all postgres peer"
    echo "local all ${PG_ROLE} trust"
} >"$PG_DATA_DIR/pg_hba.conf"
runuser -u postgres -- "$PG_BIN/pg_ctl" -D "$PG_DATA_DIR" -w -l "$PG_DATA_DIR/log" \
    -o "-c listen_addresses='' -c unix_socket_directories=$PG_SOCKET_DIR -c unix_socket_permissions=0777" start >&2
psql_admin() { runuser -u postgres -- psql -h "$PG_SOCKET_DIR" -v ON_ERROR_STOP=1 -q -d postgres "$@"; }
psql_admin -c "DROP DATABASE IF EXISTS ${PG_DATABASE}" >&2
psql_admin -c "DROP ROLE IF EXISTS ${PG_ROLE}" >&2
psql_admin -c "CREATE ROLE ${PG_ROLE} LOGIN NOSUPERUSER NOCREATEROLE CREATEDB" >&2
psql_admin -c "CREATE DATABASE ${PG_DATABASE} OWNER ${PG_ROLE}" >&2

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

echo "DATABASE_URL=postgres://${PG_ROLE}@localhost/${PG_DATABASE}?host=${PG_SOCKET_DIR}"
