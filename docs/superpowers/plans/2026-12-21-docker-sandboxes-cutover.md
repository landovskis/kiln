# Cut-over run-book: sandboxes from sbx to Docker

For the owner, at a terminal on the machine that runs Kiln. Work from top to bottom. Each stage says what to run, what you
should see, and how to go back. Write what happened in the blanks. If a result is not the expected one, stop and use that
stage's rollback.

Nothing here has been run on the real daemon, with the real key or against the served repository. What was proven, with
throwaway names, a made-up key and a stub in the provider's place, is in the live tests
(`crates/kiln-runtime/src/sandbox/live_docker.rs`).

Allow about two hours, most of it waiting for the image build, the gate and the station.

| | |
|---|---|
| Date and who | |
| Commit cut over to | |
| Commit the old daemon runs | |

## 0. Before you start

- Docker Desktop with Docker Engine 28 or newer. Older engines cannot make a network the host has no address on, and Kiln
  refuses to run without it.
- One Kiln daemon per Docker host. Two would treat each other's containers, networks and database roles as their own.
- 30 GB of free disk for the images and builds.
- A provider API key for the stations. It is not the Claude sign-in that sbx used.
- No container named `kiln-proxy`, `kiln-opa` or `kiln-postgres`, and port 47830 free.
- The served repository's git remotes hold no user name or password.

Set these once in the terminal you will use. The rest of the run-book uses them:

```
export KILN_SRC=/path/to/kiln                # the checkout you build Kiln from, at the commit to cut over to
export KILN_BIN=/path/to/kiln-runtime        # the binary the launchd job runs (ProgramArguments in the plist)
export KILN_TOML=/path/to/kiln.toml          # the configuration the launchd job names
export MAIN=/path/to/cityloom                # the served repository's main checkout
export PLIST=~/Library/LaunchAgents/app.cityloom.kiln.daemon.plist
export KILN_LOG=/path/to/kiln-daemon.log     # StandardOutPath in the plist
```

Check:

```
docker version --format '{{.Server.Version}}'
df -h /System/Volumes/Data
docker ps -a --filter name=kiln- --format '{{.Names}}'
lsof -nP -iTCP:47830 -sTCP:LISTEN
git -C "$MAIN" remote -v
```

Expected: `28` or higher; 30 GB or more available; nothing from the third and fourth commands; URLs with no `user:password@`.

Keep the old build and configuration, which every rollback needs:

```
cp -p "$KILN_BIN" "$KILN_BIN.sbx"
cp -p "$KILN_TOML" "$KILN_TOML.sbx"
```

Expected: no output. **Rollback:** nothing to undo.

Result: ____________________

## 1. Raise Docker's memory

All containers share the memory of Docker Desktop's one virtual machine. One gate job at a time peaked at 6.0 to 8.5 GB while
it compiled the tests, so 8 GB is not enough for a gate, a station and the three service containers together.

Docker Desktop, Settings, Resources, Memory limit: 16 GB, or 24 GB if the machine has 48 GB or more. Apply and restart. This
restarts every running container, yours included.

```
docker info --format '{{.MemTotal}}'
```

Expected: about 16700000000 for 16 GB (it was 8319705088, 8 GB, when this was written). The containers you use are back in
`docker ps`.

**Rollback:** set the slider back and apply.

Before: ____________________ After: ____________________

## 2. Build Kiln and the two images

The daemon keeps running on the old build. Nothing here touches it.

```
cd "$KILN_SRC"
git status --short
git rev-parse --short HEAD
cargo build --release -p kiln-runtime
crates/kiln-runtime/sandbox/build-image.sh "$MAIN" kiln-toolchain:2
crates/kiln-runtime/sandbox/build-proxy-image.sh
docker image ls --format '{{.Repository}}:{{.Tag}} {{.Size}}' | grep '^kiln-'
```

Expected: `git status` prints nothing; the third command ends with `Finished`; then `built kiln-toolchain:2`; then
`kiln-proxy:<the commit printed above>`; both images are in the list. The proxy image's tag must be the commit the binary was
built from: build both again after any new commit.

**Rollback:** `docker image rm kiln-proxy:<commit>`. Leave `kiln-toolchain:1`: the old build uses it.

Result: ____________________

## 3. The three secret files

Each holds one line and may be read by you only. Never put the key on a command line, in a chat or in `kiln.toml`.

```
install -d -m 700 ~/.config/kiln/secrets
install -m 600 /dev/null ~/.config/kiln/secrets/api-key
(umask 077; openssl rand -hex 32 > ~/.config/kiln/secrets/proxy-admin-token)
(umask 077; openssl rand -hex 32 > ~/.config/kiln/secrets/db-secret)
```

Open `~/.config/kiln/secrets/api-key` in an editor, paste the provider's API key and save. Then:

```
stat -f '%Sp %z %N' ~/.config/kiln/secrets/*
```

Expected: three lines, each starting `-rw-------`; the two random files are 65 bytes, and `api-key` is not 0.

Make `db-secret` once and keep it. The database's passwords are derived from it, so a new one later does not match the
database that is already there.

**Rollback:** `rm -r ~/.config/kiln/secrets`, and revoke the API key at the provider.

Result (sizes only, never a value): ____________________

## 4. The configuration

In `$KILN_TOML`:

1. Remove the `template` line from `[implement.gate_sandbox]`, if there is one. The new build refuses it.
2. Point `provision_script` in `[implement.gate_sandbox]` at `$KILN_SRC/crates/kiln-runtime/sandbox/provision.sh`. The script
   changed with this move.
3. Add this table, with real paths. They are absolute or start with `~/`; `$KILN_SRC` is not expanded in the file.

```
[sandbox]
image = "kiln-toolchain:2"
api_key_file = "~/.config/kiln/secrets/api-key"
admin_token_file = "~/.config/kiln/secrets/proxy-admin-token"
db_secret_file = "~/.config/kiln/secrets/db-secret"
policy_dir = "/path/to/kiln/crates/kiln-runtime/sandbox/policy"
```

On Linux, `policy_dir` and its files must be readable by every user (`chmod -R a+rX`), since OPA runs as a user of its own.

```
diff "$KILN_TOML.sbx" "$KILN_TOML"
"$KILN_SRC/target/release/kiln-runtime" daemon check --config "$KILN_TOML" --root "$MAIN"
```

Expected: the difference is only the lines above. The check loads the configuration and lists the loops it would run. While
the old daemon runs it reports the port and the locks as taken, and may exit 1 for that alone; exit 2 means the configuration
is wrong, and it says where.

The running daemon read its configuration when it started. If it restarts now it meets a table it does not know, so go on to
stage 5 without a long pause.

**Rollback:** `cp -p "$KILN_TOML.sbx" "$KILN_TOML"`

Result: ____________________

## 5. Stop the old daemon

Let running work finish first: a pass that is cut off starts again from its records, but its model tokens are spent.

```
"$KILN_BIN" daemon status --config "$KILN_TOML.sbx" --root "$MAIN"
launchctl bootout gui/$(id -u)/app.cityloom.kiln.daemon
pgrep -fl 'kiln-runtime (daemon|gate-sandbox)'
sbx ls
```

Expected: `bootout` returns within two minutes; `pgrep` prints nothing; `sbx ls` shows no running `kiln-` sandbox. If a gate is
still running in `pgrep`, wait for it.

**Rollback:** `cp -p "$KILN_TOML.sbx" "$KILN_TOML" && launchctl bootstrap gui/$(id -u) "$PLIST"`

Stopped at: ____________________

## 6. One real gate, before the daemon

A gate needs no model and no key, so it comes first. Take an issue whose red gate has already passed, so that you know the
answer. The issue is a `CLM-` number. Its worktree must have no uncommitted change.

```
export WT=/path/to/worktrees/<issue's worktree>
mkdir -p /tmp/kiln-cutover
cat > /tmp/kiln-cutover/red.json <<EOF
{
  "issue": "CLM-<number>",
  "step": "red",
  "workspace": "$WT",
  "main": "$MAIN",
  "head": "$(git -C "$WT" rev-parse HEAD)",
  "base": "origin/main",
  "red": null,
  "port": 20007,
  "faults_file": null,
  "proved": null,
  "out_dir": "/tmp/kiln-cutover",
  "timeout": { "secs": 5400, "nanos": 0 },
  "command": null,
  "restricted_uid": 2001,
  "outputs": [],
  "report": null
}
EOF
time "$KILN_SRC/target/release/kiln-runtime" gate-sandbox run --job /tmp/kiln-cutover/red.json --config "$KILN_TOML" --root "$MAIN"
echo "exit $?"
```

`head` must be the commit the red gate judged. If the branch has moved on, make a worktree at that commit
(`git -C "$MAIN" worktree add /path/to/worktrees/cutover-red <commit>`), use it as `WT`, and remove it afterwards.
`restricted_uid` is the one in `[runner]`.

In a second terminal, for the peak memory, while it runs:

```
while sleep 5; do docker stats --no-stream --format '{{.Name}} {{.MemUsage}}' | grep '^kiln-' ; done | tee /tmp/kiln-cutover/stats.txt
```

Expected: the first run also starts `kiln-proxy`, `kiln-opa` and `kiln-postgres`, and pulls OPA's and Postgres's images. The
output's first line starts with `PASS`, and the exit status is 0. The database and the container are gone afterwards:

```
docker ps -a --filter label=kiln.role --format '{{.Names}}'
docker exec -u postgres kiln-postgres psql -XAtc "SELECT datname FROM pg_database WHERE datname LIKE 'kiln_db_%'"
docker ps --filter label=kiln.infra=true --format '{{.Names}} {{.Status}}'
```

Expected: nothing, nothing, and three containers that are up.

A line that starts `REFUSED gate sandbox:` says what is wrong, with exit status 2.

### If the build is killed for memory

The gate then fails with `signal: 9, SIGKILL` from the compiler or linker. Change one thing at a time, and run the gate again:

1. Raise the container's ceiling: `memory` in `[implement.gate_sandbox]`, for example `"12g"`. It must stay below Docker's own
   limit (stage 1) by at least 2 GB.
2. If it is still killed, compile fewer crates at once. In the served repository's `.cargo/config.toml`: `[build]` with
   `jobs = 2`. `CARGO_BUILD_JOBS` in the daemon's environment does not reach a sandbox.
3. If it is still killed, make the test build lighter, in the served repository's `Cargo.toml`: `[profile.dev]` with
   `debug = "line-tables-only"`.

**Rollback:** as in stage 7.

| Gate | Result |
|---|---|
| Issue and head | |
| First line, exit status, time | |
| Peak memory of `kiln-gate-…` | |
| Peak memory of `kiln-proxy`, `kiln-opa`, `kiln-postgres` | |
| Setting changed for memory, if any | |

## 7. Start the new daemon

```
install -m 755 "$KILN_SRC/target/release/kiln-runtime" "$KILN_BIN"
"$KILN_BIN" daemon check --config "$KILN_TOML" --root "$MAIN"; echo "exit $?"
launchctl bootstrap gui/$(id -u) "$PLIST"
sleep 60
"$KILN_BIN" daemon status --config "$KILN_TOML" --root "$MAIN"
tail -n 40 "$KILN_LOG"
```

Expected: `exit 0`; the status shows a start a minute ago; the log has no `was refused` and no `sandboxes cannot be made`.

Then the services:

```
docker ps --filter label=kiln.infra=true --format '{{.Names}} {{.Status}} {{.Ports}}'
docker port kiln-proxy
docker port kiln-opa; docker port kiln-postgres
docker logs --tail 20 kiln-proxy
docker logs --tail 5 kiln-opa
```

Expected: three containers up; the proxy publishes `3130/tcp -> 127.0.0.1:47830` and nothing else; the other two publish
nothing; no error in either log.

**Rollback to the old build and sbx.** The two builds use the same Kiln database, so nothing is lost:

```
launchctl bootout gui/$(id -u)/app.cityloom.kiln.daemon
install -m 755 "$KILN_BIN.sbx" "$KILN_BIN"
cp -p "$KILN_TOML.sbx" "$KILN_TOML"
docker ps -aq --filter label=kiln.role | xargs docker rm -f
docker stop kiln-proxy kiln-opa kiln-postgres
launchctl bootstrap gui/$(id -u) "$PLIST"
"$KILN_BIN" daemon status --config "$KILN_TOML" --root "$MAIN"
```

Expected: the status shows a new start. The three stopped containers do no harm, and the next cut-over starts them again.

Started at: ____________________ Result: ____________________

## 8. One real station

The first run that uses the key. Choose the smallest issue that waits for the implementer, and let the daemon pick it up, or
run one pass by hand with the daemon stopped (never both):

```
"$KILN_BIN" implement once --max 1 --issue <KEY> --config "$KILN_TOML" --root "$MAIN"
```

Before you run it by hand, give `gh` its token as `docs/coordinator.md` says. While it runs,
`docker ps --filter label=kiln.role` shows one `kiln-implement-…` container. Check that no process in it has the key. The
comparison is made on the host, so the key does not enter the container, and only counts are printed:

```
C=$(docker ps --filter label=kiln.role --format '{{.Names}}' | head -1)
docker exec -u 0 "$C" sh -c 'cat /proc/[0-9]*/environ' | tr '\0' '\n' | grep -c '^ANTHROPIC_API_KEY=kiln-proxy$'
docker exec -u 0 "$C" sh -c 'cat /proc/[0-9]*/environ' | tr '\0' '\n' | grep -cF -f ~/.config/kiln/secrets/api-key
```

Expected: `1` or more (Claude has the placeholder, so the search sees its environment), then `0`.

Afterwards, what the policy decided and what was used:

```
docker logs --since 2h kiln-opa 2>&1 | grep '"decision_id"' | jq -c '{t: .time, state: .input.request.state, host: .input.request.host, path: .input.request.path, allow: .result.allow, reason: .result.reason}' | sort | uniq -c | tail -20
docker logs --since 2h kiln-opa 2>&1 | grep '"decision_id"' | jq -c 'select(.result.allow == false) | [.input.caller.name, .input.request.host, .result.reason]' | sort | uniq -c
docker ps -a --filter label=kiln.role --format '{{.Names}}'
```

Expected: registry hosts while the state is `Registries`, then `api.anthropic.com` with `/v1/messages` while it is `Provider`.
Kiln proves each state from inside the container, so a few refusals for `kiln-proof` are normal; a refusal for a host the
station needs is not. No container is left. The issue has moved on as it would have before.

A station that fails with "the provider refused the API key" has the wrong key in `api-key`. Correct the file, then
`docker restart kiln-proxy`; the daemon registers the sandboxes again on its next pass.

**Rollback:** as in stage 7.

| Station | Result |
|---|---|
| Issue, station, outcome, time | |
| Peak memory of its container | |
| Input and output tokens | |
| Two or three decision log lines (no secrets are in them) | |
| Refusals, if any | |

## 9. The first days

Once a day, for as long as you want to be sure:

```
"$KILN_BIN" daemon status --config "$KILN_TOML" --root "$MAIN"
docker stats --no-stream --format '{{.Name}} {{.MemUsage}}' | grep '^kiln-'
docker ps -a --filter label=kiln.role --format '{{.Names}} {{.RunningFor}}'
docker network ls --filter name=kiln-net- --format '{{.Name}}' | wc -l
docker system df
```

Expected: no sandbox older than the longest gate, and a handful of networks at most (idle ones are swept).

Idle memory measured with the live tests, for comparison:

| Container, idle | Memory |
|---|---|
| `kiln-proxy` | 3 MiB |
| `kiln-opa` | 15 MiB |
| `kiln-postgres` | 43 MiB |
| one sandbox, nothing running in it | 2 MiB |

**Rollback:** as in stage 7, for as long as stage 10 has not been done.

Notes: ____________________

## 10. Clean up what sbx left

Only once you are satisfied, since after this the rollback in stage 7 no longer works. Look at each list before you remove
anything, and leave what is not Kiln's (names that do not start with `kiln-`).

```
sbx ls
sbx rm <each kiln- sandbox you have checked>
sbx template ls
docker image rm kiln-toolchain:1
docker image ls --format '{{.Repository}}:{{.Tag}}' | grep '^kiln-proxy:'
docker image rm <each kiln-proxy tag but the current one>
rm "$KILN_BIN.sbx" "$KILN_TOML.sbx"
rm -r /tmp/kiln-cutover
```

Expected: `sbx ls` shows no `kiln-` sandbox, and one `kiln-proxy` image is left. If you use sbx for nothing else, uninstall it
and give the memory it had to Docker.

**Rollback:** none but a new build of the old commit, a new `kiln-toolchain:1` from it, and a new sign-in for sbx.

Done on: ____________________
