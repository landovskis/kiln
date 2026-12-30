#!/bin/sh
# Kiln's replay of one candidate bug, run by `gates::sandbox::run_job` for the `app` step as the restricted user in the clone
# (`/work/repo`), with no network, in a sandbox of its own (so a build of `main` the candidate has not touched). FIXED and TRUSTED.
# It serves the app (explore-serve.sh), replays the candidate's steps twice in fresh browsers and writes /tmp/gate-out/replay.json
# and, when the second run reproduced the bug, /tmp/gate-out/shot.png. Its exit status is 0 only when replay.json was written.
#
#   explore-replay.sh <port> <candidate as JSON>
set -eu

if [ "$#" -ne 2 ]; then
    echo "explore-replay.sh: usage: <port> <candidate>" >&2
    exit 64
fi
port=$1
candidate=$2
out=/tmp/gate-out

sh /opt/kiln/factory/scripts/explore-serve.sh "$port" >/tmp/serve.log 2>&1 &
server=$!
trap 'kill "$server" 2>/dev/null || true' EXIT INT TERM

tries=0
until node -e "require('net').connect($port,'127.0.0.1').on('connect',()=>process.exit(0)).on('error',()=>process.exit(1))" 2>/dev/null; do
    tries=$((tries + 1))
    if [ "$tries" -gt 600 ]; then
        echo "explore-replay.sh: the app never answered" >&2
        exit 1
    fi
    if ! kill -0 "$server" 2>/dev/null; then
        echo "explore-replay.sh: the app stopped" >&2
        exit 1
    fi
    sleep 1
done

cd /work/repo/tests/e2e
NODE_PATH="$PWD/node_modules" PORT="$port" OUT="$out" node /opt/kiln/factory/scripts/explore-replay.cjs "$candidate" >&2
if [ ! -s "$out/replay.json" ]; then
    echo "explore-replay.sh: no verdict was written" >&2
    exit 1
fi
