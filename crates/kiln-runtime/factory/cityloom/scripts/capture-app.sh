#!/bin/sh
# Kiln's capture of the running app, run by `gates::sandbox::run_job` for the `app` step as the restricted user in the clone
# (`/work/repo`), with no network. FIXED and TRUSTED: it is read from the factory folder's read-only mount (/opt/kiln/factory),
# never from the branch. It builds the app, serves it on the issue's port, and takes one full-page screenshot for each `<lang> <url> <file>` it is
# given, writing `<file>` into /tmp/gate-out (the only folder Kiln reads from). Its exit status is 0 only when every screenshot
# was made; nothing it prints is evidence. The pictures are INITIAL loads of the pages (a cold load, not the feature exercised; a page that needs
# a project may land on index.html?missing=1, which this script cannot tell).
#
#   capture-app.sh <port> <lang> <url> <file> [<lang> <url> <file> ...]
set -eu

if [ "$#" -lt 4 ] || [ $((($# - 1) % 3)) -ne 0 ]; then
    echo "capture-app.sh: usage: <port> (<lang> <url> <file>)..." >&2
    exit 64
fi
port=$1
shift
out=/tmp/gate-out
cd /work/repo
PATH="/opt/kiln/tools/bin:$PATH"
export PATH

# The WebAssembly module and the test-provider server, as CityLoom's browser tests build them, from the already fetched
# dependencies (the user's bazelrc has `common --nofetch`).
./scripts/build.sh --quick >&2
bazel build --config=erase //crates/server/cityloom_api:cityloom_api >&2

# The server's keys are fixed test values, not secrets (as tests/e2e/playwright.config.ts has them); DATABASE_URL is the sandbox's own.
b64() { head -c "$2" /dev/zero | tr '\0' "$1" | base64 | tr -d '\n'; }
WEB_ROOT=web E2E_PORT="$port" BASE_URL="http://127.0.0.1:$port" FAKE_PROVIDER=1 \
    COOKIE_KEY="$(b64 '\007' 64)" DATA_KEYS="1:$(b64 '\001' 32)" DATA_KEY_CURRENT=1 LOOKUP_KEY="$(b64 '\003' 32)" \
    bazel-bin/crates/server/cityloom_api/cityloom_api >/tmp/server.log 2>&1 &
server=$!
trap 'kill "$server" 2>/dev/null || true' EXIT INT TERM

tries=0
until curl -fsS -o /dev/null "http://127.0.0.1:$port/map.html" 2>/dev/null; do
    tries=$((tries + 1))
    if [ "$tries" -gt 60 ]; then
        echo "capture-app.sh: the server never answered" >&2
        exit 1
    fi
    if ! kill -0 "$server" 2>/dev/null; then
        echo "capture-app.sh: the server stopped" >&2
        exit 1
    fi
    sleep 1
done

while [ "$#" -gt 0 ]; do
    lang=$1
    url=$2
    file=$3
    shift 3
    bazel run //tests/e2e:playwright -- screenshot --full-page --lang "$lang" "$url" "$out/$file" >&2
    if [ ! -s "$out/$file" ]; then
        echo "capture-app.sh: no screenshot was made for $url" >&2
        exit 1
    fi
done
