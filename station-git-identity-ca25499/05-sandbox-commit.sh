#!/usr/bin/env bash
# One real sbx sandbox per case, made the way Kiln makes one (sandbox/net.rs create_args, sandbox/mod.rs exec_args).
# $1 = with|without the two identity steps.
set -u
case_="$1"
name="evidence-identity-$case_"            # not `kiln-`: the daemon's stale sweep owns that prefix
src=<scratch>/sbx-src-$case_
rm -rf "$src"; mkdir -p "$src"
git -C "$src" init -q && git -C "$src" -c user.name=host -c user.email=host@host commit -q --allow-empty -m base
sbx rm --force "$name" >/dev/null 2>&1
echo "\$ sbx create claude <src> --clone --template kiln-toolchain:1 --pull never --name $name --skills off --static-mcp none --cpus 2 --memory 4g --no-progress"
sbx create claude "$src" --clone --template kiln-toolchain:1 --pull never --name "$name" --skills off --static-mcp none --cpus 2 --memory 4g --no-progress >/dev/null 2>&1; echo "(exit $?)"
root() { echo "# sbx exec --user root $name $*"; sbx exec --user root "$name" "$@" || echo "(exit $?)"; }
station() { echo "\$ sbx exec --user 2001 --env HOME=/home/station --workdir <src> $name $*"; sbx exec --user 2001 --env HOME=/home/station --workdir "$src" "$name" "$@" 2>&1; echo "(exit $?)"; }
echo "== case: $case_ the identity steps =="
# setup_commands(2001, <src>), in order, as the unit test pins them; the two `cp` steps of the Claude credential and
# their `chmod 600` are left out (no credential is used in this check).
root useradd -u 2001 -m -d /home/station -s /bin/sh station
root mkdir -p /home/station/.claude
root git config --file /home/station/.gitconfig safe.directory "$src"
if [ "$case_" = with ]; then
  root git config --file /home/station/.gitconfig user.name Kiln
  root git config --file /home/station/.gitconfig user.email kiln@users.noreply.github.com
fi
root chown -R 2001:2001 /home/station
root chmod 700 /home/station /home/station/.claude
root chown -R 2001:2001 "$src"
echo
station cat /home/station/.gitconfig
station sh -c 'echo test > t.txt'
station git add t.txt
station git commit -q -m "Red commit" -m "Factory-Red: CLM-171"
station git log -1 --format='author: %an <%ae>  committer: %cn <%ce>'
sbx rm --force "$name" >/dev/null 2>&1
rm -rf "$src"
