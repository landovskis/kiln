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

- Docker Desktop with Docker Engine 28 or newer. Kiln makes no sandbox on an older one, which cannot keep the host off a
  sandbox's network (26 and older do not even say so).
- One Kiln daemon per Docker host. Two would treat each other's containers, networks and database roles as their own.
- Docker healthy: it can write, and the containers you use are up.
- At least 25 GB free on the Mac's disk before you build anything, and nothing else filling it meanwhile. Docker keeps its own
  disk in a file there. When the Mac's disk is full, Docker's disk can turn read-only, and that takes down every container on
  the machine, other projects' databases included, until Docker Desktop is restarted.
- A provider API key for the stations. It is not the Claude sign-in that sbx used.
- No container named `kiln-proxy`, `kiln-opa` or `kiln-postgres`, and port 47830 free.
- The served repository's git remotes hold no user name or password.
- The new version in a checkout of its own. The old daemon's gates read files from the checkout it was set up from (the
  provision script), and this move changed that script in a way the old build cannot use. So never update that checkout
  while the old build may still run. A second worktree will do:
  `git -C /path/to/old/kiln worktree add --detach /path/to/kiln-docker <commit to cut over to>`.

Set these once in the terminal you will use. The rest of the run-book uses them:

```
export KILN_SRC=/path/to/kiln-docker         # the new, separate checkout, at the commit to cut over to
export KILN_BIN=/path/to/kiln-runtime        # the binary the launchd job runs (ProgramArguments in the plist)
export KILN_TOML=/path/to/kiln.toml          # the configuration the launchd job names
export MAIN=/path/to/cityloom                # the served repository's main checkout
export PLIST=~/Library/LaunchAgents/app.cityloom.kiln.daemon.plist
export KILN_LOG=/path/to/kiln-daemon.log     # StandardOutPath in the plist
export KILN_SAVED=~/kiln-before-docker       # where the old build, configuration and script are kept
```

Check:

```
docker version --format '{{.Server.Version}}'
df -h /System/Volumes/Data
docker volume create kiln-write-check && docker volume rm kiln-write-check
docker ps --format '{{.Names}} {{.Status}}'
docker ps -a --filter name=kiln- --format '{{.Names}}'
lsof -nP -iTCP:47830 -sTCP:LISTEN
git -C "$MAIN" remote -v
```

Expected: `28` or higher; 25 GB or more available; `kiln-write-check` twice (an error such as `read-only file system` means that
Docker is not healthy: stop here); the containers you use, up; nothing from the next two commands; URLs with no
`user:password@`.

Where the old daemon's binary and provision script are:

```
plutil -extract ProgramArguments.0 raw "$PLIST"
export OLD_SCRIPT=$(sed -n 's/^[[:space:]]*provision_script[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$KILN_TOML")
echo "$OLD_SCRIPT"
grep -c '^echo "DATABASE_URL=' "$OLD_SCRIPT"
```

Expected:

- The first line, the binary the plist runs, is `$KILN_BIN`. It must be a copy, not a file in some checkout's `target/release`, which the next build there
  replaces. If it is one, copy it to a place of its own, name that in the plist and load the job again before you go on.
- One absolute path, outside `$KILN_SRC`.
- `1`. A `0` means the script is already the new one, and the old build's gates fail with it. Put the old one back before you go
  on: `git show <commit the old daemon runs>:crates/kiln-runtime/sandbox/provision.sh`.

Keep the old build, configuration and script, which a rollback puts back together. The block keeps what an earlier run of it
saved. Do not run it again once stage 5 has printed `swapped`: the live files are then no longer the old ones.

```
install -d -m 700 "$KILN_SAVED"
cp -pn "$KILN_BIN" "$KILN_SAVED/kiln-runtime"
cp -pn "$KILN_TOML" "$KILN_SAVED/kiln.toml"
cp -pn "$OLD_SCRIPT" "$KILN_SAVED/provision.sh"
[ -e "$KILN_SAVED/provision.path" ] || printf '%s\n' "$OLD_SCRIPT" > "$KILN_SAVED/provision.path"
cmp "$KILN_BIN" "$KILN_SAVED/kiln-runtime" && cmp "$KILN_TOML" "$KILN_SAVED/kiln.toml" && cmp "$OLD_SCRIPT" "$KILN_SAVED/provision.sh" && echo saved
```

Expected: `saved`. **Rollback:** nothing to undo.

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

The daemon keeps running on the old build. Nothing here touches it, as long as `$KILN_SRC` is not the checkout it was set up
from and `$KILN_BIN` is not `$KILN_SRC/target/release/kiln-runtime`:

```
case "$KILN_BIN" in "$KILN_SRC"/*) echo "STOP: KILN_BIN is inside KILN_SRC";; esac
case "$OLD_SCRIPT" in "$KILN_SRC"/*) echo "STOP: the old daemon uses KILN_SRC";; esac
```

Expected: no output. Then:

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

**Make `db-secret` once and keep it.** The database's passwords are derived from it. Kiln sets a work item's password again, from
the file, before each sandbox that needs it, so a new secret locks out only the sandboxes that are running. But the superuser's
password is set once, when the database's volume is first made, and would no longer match. Kiln itself does not use that one (it
works inside the container); you would need it to log in over the network. The commands below make only the files that are missing, so they can be run again.

```
S=~/.config/kiln/secrets
install -d -m 700 "$S"
[ -e "$S/api-key" ] || install -m 600 /dev/null "$S/api-key"
[ -e "$S/proxy-admin-token" ] || (umask 077; openssl rand -hex 32 > "$S/proxy-admin-token")
[ -e "$S/db-secret" ] || (umask 077; openssl rand -hex 32 > "$S/db-secret")
```

Open `~/.config/kiln/secrets/api-key` in an editor, paste the provider's API key and save: one line, with no blank line before or
after it. Then:

```
stat -f '%Sp %z %N' ~/.config/kiln/secrets/*
awk 'NF == 1 { n++ } END { exit !(NR == 1 && n == 1) }' ~/.config/kiln/secrets/api-key && echo "one line"
```

Expected: three lines, each starting `-rw-------`; the two random files are 65 bytes, and `api-key` is not 0. Then `one line`; if it
is missing, the file is empty or has a blank or second line, and stage 8's search for the key would match everything.

**Rollback:** none needed: the old build does not read them. To give up the move for good, revoke the API key at the provider,
remove the database's volume (`docker volume rm kiln-postgres-data`, if it is there), and only then
`rm -r ~/.config/kiln/secrets`.

Result (sizes only, never a value): ____________________

## 4. The configuration

Work on a copy. The old daemon's gates are processes of their own that read `$KILN_TOML` again each time, so the live file
stays as it is until the daemon is stopped (stage 5).

```
export NEW_TOML="$KILN_TOML.docker"
[ -e "$NEW_TOML" ] || cp -p "$KILN_TOML" "$NEW_TOML"
```

In `$NEW_TOML`:

1. Remove the `template` line from `[implement.gate_sandbox]`, if there is one.
2. Point `provision_script` in `[implement.gate_sandbox]` at `$KILN_SRC/crates/kiln-runtime/sandbox/provision.sh`.
3. Add this table, with real paths. They are absolute or start with `~/`; `$KILN_SRC` is not expanded in the file.

```
[sandbox]
image = "kiln-toolchain:2"
api_key_file = "~/.config/kiln/secrets/api-key"
admin_token_file = "~/.config/kiln/secrets/proxy-admin-token"
db_secret_file = "~/.config/kiln/secrets/db-secret"
policy_dir = "/path/to/kiln-docker/crates/kiln-runtime/sandbox/policy"
```

On Linux, `policy_dir` and its files must be readable by every user (`chmod -R a+rX`), since OPA runs as a user of its own.

```
diff "$KILN_TOML" "$NEW_TOML" && echo "STOP: the copy has no change"
"$KILN_SRC/target/release/kiln-runtime" daemon check --config "$NEW_TOML" --root "$MAIN"; echo "exit $?"
```

Expected: the difference is the lines above and nothing else (`STOP: the copy has no change` means that you have not edited or not
saved `$NEW_TOML`: stage 5 would put nothing in place), and the check prints:

- `ok   [sandbox] settings are valid`. A `FAIL [sandbox] has problems:` line names each missing or wrong setting.
- `note the <name> loop would run` for every loop the old daemon runs. A bad setting in another section shows only here, as
  `note the implement loop would not run: ...`: a `template` line you left in does.

While the old daemon runs, the check reports its port as taken (`cannot be bound`) and exits 1; any other `FAIL` line is a
mistake. Exit 2 means the file could not be read as a configuration, and the message says why.

**Rollback:** `rm "$NEW_TOML"`. The live file has not changed.

Result: ____________________

## 5. Stop the old daemon and put the configuration in place

Let running work finish first: a pass that is cut off starts again from its records, but its model tokens are spent.

```
"$KILN_BIN" daemon status --config "$KILN_TOML" --root "$MAIN"
launchctl bootout gui/$(id -u)/app.cityloom.kiln.daemon
pgrep -fl 'kiln-runtime (daemon|gate-sandbox|implement)'
sbx ls
```

Expected: `bootout` returns within two minutes; `pgrep` prints nothing; `sbx ls` shows no running `kiln-` sandbox. If a gate
or a pass is still running in `pgrep`, wait for it: it still uses the old configuration and script.

Only when `pgrep` prints nothing:

```
if cmp -s "$KILN_SAVED/kiln.toml" "$NEW_TOML"; then
    echo "STOP: the new configuration is the old one: do stage 4"
elif cmp -s "$KILN_TOML" "$NEW_TOML"; then
    echo "already swapped: nothing done"
elif cmp "$KILN_TOML" "$KILN_SAVED/kiln.toml"; then
    cp -p "$NEW_TOML" "$KILN_TOML" && echo swapped
fi
```

Expected: `swapped`. From here on, do not run this block or stage 0's saving again, unless you have rolled back.

If `cmp` finds a difference and the block has never printed `swapped`, the live file was edited since stage 0: carry the edit
into `$NEW_TOML` and into `$KILN_SAVED/kiln.toml`, and run the block again. If it has printed `swapped`, leave
`$KILN_SAVED/kiln.toml` alone: it is the old build's configuration.

**Rollback:** as in stage 7.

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
  "base": "$(git -C "$WT" merge-base origin/main HEAD)",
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

`base` is the commit the branch started from, as Kiln itself gives it. If the factory's `github.base` is not `main`, put that
branch in its place. `head` must be the commit the red gate judged. If the branch has moved on, make a worktree at that commit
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
   limit (stage 1) by at least 2 GB. Make the change in both `$KILN_TOML` and `$KILN_TOML.docker`: a rollback replaces the first,
   and the next cut-over starts from the second.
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

Expected: `exit 0`, with `ok   [sandbox] settings are valid`; the status shows a start a minute ago; the log has no `was refused` and no `sandboxes cannot be made`.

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

**Rollback to the old build and sbx.** It puts the binary, the configuration and the provision script back together, whatever
stage you are in. The two builds use the same Kiln database, so nothing is lost. First stop the daemon, and let its gates end:

```
launchctl bootout gui/$(id -u)/app.cityloom.kiln.daemon
pgrep -fl 'kiln-runtime (daemon|gate-sandbox|implement)'
docker ps --filter label=kiln.role --format '{{.Names}} {{.RunningFor}}'
```

Expected: `bootout` says `No such process` if the daemon was already stopped, which is fine; the other two print nothing. A gate
or a pass in `pgrep` is still working: wait for it, since the next command **force-removes every sandbox container of Kiln's**,
running or not, and a gate cut off that way has to run again. A container with no `kiln-runtime` process is a leftover.

```
docker ps -aq --filter label=kiln.role | xargs docker rm -f
docker stop kiln-proxy kiln-opa kiln-postgres
install -m 755 "$KILN_SAVED/kiln-runtime" "$KILN_BIN"
cp -p "$KILN_SAVED/kiln.toml" "$KILN_TOML"
cp -p "$KILN_SAVED/provision.sh" "$(cat "$KILN_SAVED/provision.path")"
cmp "$KILN_SAVED/kiln-runtime" "$KILN_BIN" && cmp "$KILN_SAVED/kiln.toml" "$KILN_TOML" && cmp "$KILN_SAVED/provision.sh" "$(cat "$KILN_SAVED/provision.path")" && echo restored
```

Expected: `restored`. If there was no container, `docker rm` or `docker stop` says so, which is fine. Only then:

```
launchctl bootstrap gui/$(id -u) "$PLIST"
"$KILN_BIN" daemon status --config "$KILN_TOML" --root "$MAIN"
```

Expected: the status shows a new start. The three stopped containers do no harm, and the next cut-over starts them again. Your
new configuration is still in `$KILN_TOML.docker`.

Started at: ____________________ Result: ____________________

## 8. One real station

The first run that uses the key. Choose the smallest issue that waits for the implementer, and let the daemon pick it up, or
run one pass by hand with the daemon stopped (never both):

```
"$KILN_BIN" implement once --max 1 --issue <KEY> --config "$KILN_TOML" --root "$MAIN"
```

Before you run it by hand, give `gh` its token as `docs/coordinator.md` says. While it runs,
`docker ps --filter label=kiln.role` shows one `kiln-implement-…` container. Check that no process in it has the key. The look is
taken as the restricted user (`restricted_uid` in `[runner]`), whose processes Claude and its commands are: the container's root
may not read their environment. The comparison is made on the host, so the key does not enter the container, and only counts
are printed. The key's file must be one line with no blank line (stage 3's `awk` check, repeated here): `grep` takes each line as
something to look for, and a blank one matches everything.

```
awk 'NF == 1 { n++ } END { exit !(NR == 1 && n == 1) }' ~/.config/kiln/secrets/api-key && echo "one line"
C=$(docker ps --filter label=kiln.role --format '{{.Names}}' | head -1)
docker exec -u 2001 "$C" sh -c 'cat /proc/[0-9]*/environ 2>/dev/null' | tr '\0' '\n' | grep -c '^ANTHROPIC_API_KEY=kiln-proxy$'
docker exec -u 2001 "$C" sh -c 'cat /proc/[0-9]*/environ 2>/dev/null' | tr '\0' '\n' | grep -cF -f ~/.config/kiln/secrets/api-key
```

Expected: `one line`, then `1` or more (Claude has the placeholder, so the search sees its environment), then `0`. If the first
count is `0`, Claude is not running yet, and the second says nothing: run both again.

Afterwards, what the policy decided and what was used:

```
docker logs --since 2h kiln-opa 2>&1 | grep '"decision_id"' | jq -c '{t: .time, state: .input.request.state, host: .input.request.host, path: .input.request.path, allow: .result.allow, reason: .result.reason}' | sort | uniq -c | tail -20
docker logs --since 2h kiln-opa 2>&1 | grep '"decision_id"' | jq -c 'select(.result.allow == false) | [.input.caller.name, .input.request.host, .result.reason]' | sort | uniq -c
docker ps -a --filter label=kiln.role --format '{{.Names}}'
```

Expected: registry hosts while the state is `Registries`, then `api.anthropic.com` with `/v1/messages` while it is `Provider`.
Kiln proves each state from inside the container, so a few refusals for `kiln-proof` are normal; a refusal for a host the
station needs is not. No container is left. The issue has moved on as it would have before.

A station that fails with "the provider refused the API key" has the wrong key in `api-key`. Correct the file, wait until
no station or gate is running (`docker ps --filter label=kiln.role` lists nothing), then `docker restart kiln-proxy`: the proxy
reads the key only when it starts, and a restarted one refuses every sandbox it knew until the daemon's next pass registers it
again, so a run that is under way fails.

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

Expected: no sandbox older than the longest gate, and about one network for each work item that had a sandbox in the last hour or
two. A work item's network is kept between its sandboxes and swept, once it is an hour old and idle, before a later gate or
station; a self-check's own network goes with its sandbox. A number that keeps growing is a fault: each network holds one of
Docker's address ranges, and Docker has only a few dozen for the whole machine.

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
rm -r "$KILN_SAVED"
rm "$KILN_TOML.docker"
rm -r /tmp/kiln-cutover
```

Expected: `sbx ls` shows no `kiln-` sandbox, and one `kiln-proxy` image is left. If you use sbx for nothing else, uninstall it
and give the memory it had to Docker.

**Rollback:** none but a new build of the old commit, a new `kiln-toolchain:1` from it, and a new sign-in for sbx.

Done on: ____________________
