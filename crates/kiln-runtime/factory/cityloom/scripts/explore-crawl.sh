#!/bin/sh
# Kiln's crawl of the running app for an exploratory run, run by `gates::sandbox::run_job` for the `app` step as the restricted
# user in the clone (`/work/repo`), with no network. FIXED and TRUSTED: read from the factory folder's read-only mount, never from
# the branch. It builds the app, serves it on the run's port with the seeded fixture data and no credentials (as capture-app.sh
# does), visits every page under web/ in English and in fr-CA, and writes what it saw to /tmp/gate-out/crawl.json: the pages, and
# observations of four kinds (console_error, visible_text, failed_request, missing_element). Everything in it is DATA about the
# app, untrusted text; Kiln reads it with a strict parser. Its exit status is 0 only when the file was written.
#
#   explore-crawl.sh <port>
set -eu

if [ "$#" -ne 1 ]; then
    echo "explore-crawl.sh: usage: <port>" >&2
    exit 64
fi
port=$1
out=/tmp/gate-out
cd /work/repo
PATH="/opt/kiln/tools/bin:$PATH"
export PATH

just build >&2
just server >&2

b64() { head -c "$2" /dev/zero | tr '\0' "$1" | base64 | tr -d '\n'; }
WEB_ROOT=web E2E_PORT="$port" BASE_URL="http://127.0.0.1:$port" FAKE_PROVIDER=1 \
    COOKIE_KEY="$(b64 '\007' 64)" DATA_KEYS="1:$(b64 '\001' 32)" DATA_KEY_CURRENT=1 LOOKUP_KEY="$(b64 '\003' 32)" \
    target/e2e/cityloom_api >/tmp/server.log 2>&1 &
server=$!
trap 'kill "$server" 2>/dev/null || true' EXIT INT TERM

tries=0
until curl -fsS -o /dev/null "http://127.0.0.1:$port/map.html" 2>/dev/null; do
    tries=$((tries + 1))
    if [ "$tries" -gt 60 ]; then
        echo "explore-crawl.sh: the server never answered" >&2
        exit 1
    fi
    if ! kill -0 "$server" 2>/dev/null; then
        echo "explore-crawl.sh: the server stopped" >&2
        exit 1
    fi
    sleep 1
done

# The pages are the .html files directly under web/; the crawler runs where Playwright is installed.
cd tests/e2e
NODE_PATH="$PWD/node_modules" PORT="$port" OUT="$out/crawl.json" PAGES="$(cd /work/repo/web && ls -1 ./*.html | sed 's|^\./|/|' | tr '\n' ' ')" \
    node /opt/kiln/factory/scripts/explore-crawl.cjs >&2
if [ ! -s "$out/crawl.json" ]; then
    echo "explore-crawl.sh: no crawl was written" >&2
    exit 1
fi
