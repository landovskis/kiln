#!/bin/sh
# Builds the app in the clone (`/work/repo`) and serves it on the given port with the seeded fixture data and no credentials, in
# the foreground, for the explore station's driver wrapper (which starts it once, in the background, on the station's first
# call). FIXED and TRUSTED: Kiln puts it in the sandbox; the model never writes it. The same build and environment as
# explore-crawl.sh and capture-app.sh.
#
#   explore-serve.sh <port>
set -eu

if [ "$#" -ne 1 ]; then
    echo "explore-serve.sh: usage: <port>" >&2
    exit 64
fi
port=$1
cd /work/repo
PATH="/opt/kiln/tools/bin:$PATH"
export PATH

just build >&2
just server >&2

b64() { head -c "$2" /dev/zero | tr '\0' "$1" | base64 | tr -d '\n'; }
WEB_ROOT=web E2E_PORT="$port" BASE_URL="http://127.0.0.1:$port" FAKE_PROVIDER=1 \
    COOKIE_KEY="$(b64 '\007' 64)" DATA_KEYS="1:$(b64 '\001' 32)" DATA_KEY_CURRENT=1 LOOKUP_KEY="$(b64 '\003' 32)" \
    exec target/e2e/cityloom_api
