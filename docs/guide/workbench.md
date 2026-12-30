# The workbench

The daemon records where every issue is (the shadow pass, in every paired repository) after a live run of any loop, at most every five minutes for each paired repository, up to 15 minutes (three repositories or more), so the stored line, and the workbench over it, follows what the loops do; a failed recording is logged and never fails the run, and a `--dry-run` daemon records nothing.

`kiln-workbench` is a view of the stored line, which can also pause and resume a project: overview (what was recently completed, what needs you and what is running), the pipeline of every product (its
issues under the phases Intake, Plan, Build, Merge and Deploy, then Handed back, Done and Other; each phase with its loop's
newest run, each card with its issue's), an issue (where it is among the phases, its loop runs, places, attempts and
deploy actions), a loop run (`#/run/<id>`: how it ended, and each task's gate checks, guard verdicts and runs in order),
an agent run's activity (below), the projects (to [pause and resume](#pausing-a-project) them) and health. A bug an [exploratory run](loops/explore.md) filed, waiting in `Bug review`, is among the issues that need you ("Judge") and in the pipeline's "Handed back" column; a run's own work item is shown nowhere. The pipeline shows all products at once, or one chosen with the filter
(`#/pipeline/<product>`). Old `#/line/...` links open the pipeline; one that names a project whose product is called otherwise says no product is called that, and offers all of them. It reads Kiln's database and writes one table of it, `project_pauses` (see
[Pausing a project](#pausing-a-project)); it writes nothing else there, and nothing to Linear, GitHub or git. (When a writer was killed mid-commit, the next
read or pause first rolls its journal back.) It is the
`kiln-workbench` crate (the API, the `kiln-workbench` command and the Leptos front end, compiled to
WebAssembly), with the types they share in `kiln-api`.

The overview has three cards:

- **Recently Completed**: the configured projects' issues that reached Done in the last 7 days, newest first. The time is
  when a shadow pass first saw the issue done, so it is only as precise as the recording above. An issue the store never
  saw unfinished is not listed, as when it was done is not known: so one done before the store existed, or between two
  passes after it was created. An issue with a merged PR waits for its deploy before it is listed, unless it carries a wait label while Done (a failed
  deploy whose issue could not be moved back): that one is listed. Canceled and
  duplicate issues are not read, though one changed to either after it was listed as done stays for the 7 days.
- **Needs Attention**: what waits for your decision or approval, then what to check, an open merge stop first.
- **Running**: below.

Build the front end (once: `cargo install trunk --locked`), from the repository root:

```
./scripts/build-workbench.sh
```

The bundle is written to `crates/kiln-workbench/dist` and is not committed. Prefix the script with
`RUSTUP_TOOLCHAIN=stable-aarch64-apple-darwin` on a Mac whose default rustup host is x86_64.

Configure: the workbench reads the same `kiln.toml` as `kiln-runtime` (see [Set up](../getting-started/installation.md)): the top-level `db_path`
(Kiln's database; a missing file reads as empty and is never created) and its own `[workbench]` table, with `port`,
`static_dir` (the built `dist`; nothing outside it is served),
and optionally `hidden_token_file` and `stale_after_secs` (default 1800). It ignores the rest of the file, and refuses a
key in `[workbench]` that it does not know. The server listens on 127.0.0.1 only, on a port
other than the webhook listener's. There is no bind option, and a `bind` key is refused.

A screen calls itself stale when a repository it shows has not been recorded without read errors for
`stale_after_secs`: a repository whose passes keep failing, or that no pass has reached, makes it stale even while
others record. Health lists each repository with its last such recording and marks the stale ones. When upgrading, restart
the daemon before `kiln-workbench`: a daemon from before this version ignores pauses made in the workbench (see
[the upgrade steps](upgrading.md#upgrading-from-kiln-workbenchtoml)). Until a pass has written the catalog, the workbench shows no
projects and nothing waiting. Only a live daemon with at least one loop enabled gets that far.

The repositories, products and projects come from the database, so there is nothing to list here. The daemon's recording
pass writes them from `kiln.toml`: a product is a `[[products]]` entry, or without a `[workspace]`
the `team` of a project. A repository that leaves `[workspace]` leaves the workbench at the next recording. `/api/overview` counts
each product's issues in flight and PRs awaiting approval against the caps of its primary repository; no page shows
them.

Run:

```
cargo run -p kiln-workbench --release -- --config ~/.config/kiln/kiln.toml
```

or keep it running with launchd (`deploy/kiln.workbench.plist.example`; copy it to `~/Library/LaunchAgents/`, replace the
placeholders):

```
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/app.cityloom.kiln.workbench.plist
launchctl bootout gui/$(id -u)/app.cityloom.kiln.workbench
```

Then open `http://127.0.0.1:<port>/`.

## Pausing a project

The **Projects** page (`#/projects`) lists every project under its product, each Running or Paused, with a button to
pause or resume it. A change applies from the next pass: it does not stop a run under way. Resuming asks first, as it can
start work that spends API credit; pausing does not ask. If a change is refused the page says why, and each row keeps
showing what the server last reported. It needs no token: anyone who can use a browser on this Mac can use it.

The page uses two requests. `GET /api/projects` lists every project the last recording pass found, ordered by product, then name:

```
{"projects":[{"id":"<linear project id>","name":"web","product":"Shop","paused":false}]}
```

To pause or resume one, send `POST /api/project/<id>/pause` with the body `{"paused": true}` or `{"paused": false}`,
`Content-Type: application/json` and an `Origin` header naming the workbench itself; no token is asked for. **Resuming a
project can start work that spends API credit.**

```
curl -X POST http://127.0.0.1:8788/api/project/<id>/pause \
  -H 'Origin: http://127.0.0.1:8788' -H 'Content-Type: application/json' -d '{"paused": true}'
```

The answer to a stored change is the body sent. Otherwise nothing is written: 400 for a body that is not that object,
403 for a missing or foreign `Host` or `Origin`, 404 for an id that is not listed, 409 when there is no database or it
has no pause table yet (start a `kiln-runtime` daemon of this version, or upgrade and restart an older one: it makes both
when it starts, and records the projects after its first live run of a loop), 413 for a body over 1024 bytes, 415 for another content type,
503 when the database is busy for 2 seconds, and 500 when it cannot be written. The workbench never creates the database.

## Running and agent activity

**This has not yet been proven on a real agent run.** It is tested with fakes and looked at over the fixture database.
That output streams through `docker exec` was checked with `sh`, not with Claude Code.

The overview's "Running" card lists, oldest first:

- each agent run of the configured repository, with how long it has been running and the age of its last action;
- each gate or build step of the implement loop, only while the step's own lease is unexpired. A step's record names no
  repository, so every step is listed. A background step that has ended but has not been collected says "finished,
  waiting to be collected" until that lease passes;
- the merge loop's `just db`, `npm ci`, `just test-host`, `just test-wasm` and `just format-check`, as `batch <stamp>`.

Other short work (pushes, API calls, deploy probes) is not listed. A row comes from a lease, not from a look at the
process: an agent's or a merge command's lasts its timeout plus 5 minutes (an agent's is renewed about once a minute), so
one whose Kiln died stays listed until then. Clearing it at the end waits up to 10 s for the database. If that fails too,
an agent run whose attempt was recorded is still left out of the list, but a merge command stays listed until its lease
passes.

An agent's name in the list, and "Actions" beside each attempt on the issue page, open its activity page
(`#/agent/<issue>/<station>/<started_at>`): the run's state and the date and time it started, then its actions, oldest
first. Times are UTC; an action's has no date.
An action is a tool name (masked, and cut at 64 characters) with its main argument (masked, and cut as described below):
the command for Bash, the path for Read, Edit, Write and
NotebookEdit, the pattern and path for Grep and Glob, the URL or query for WebFetch and WebSearch, and nothing for other
tools. Command output, agent messages and tool results are not recorded; text written inside a command (a heredoc, say)
is part of the command and is. Gate, build and merge commands have no feed. Both pages refresh every 5 seconds and say
when what they show has stopped updating.

How much is kept:

- A feed is kept for at least 7 days from the run's start, including failed, timed-out and interrupted runs. Older feeds
  are deleted only when another agent run starts, so a quiet Kiln keeps them longer.
- A run keeps its first 5000 actions, and the page says when later ones were left out. The page shows the newest 500 and
  says how many earlier ones it does not show.
- An action's text is cut at 2000 characters. Of a command over 16 KiB, only the start is examined and kept.
- Recording never fails or changes a run. A write during a run waits only briefly for the database; one that fails is
  tried again, at most once a second, and the actions wait for it (no more than the run keeps). Those still unwritten
  after the tries at the run's end are lost. The run's first failed write is reported on stderr, as is a failure at its
  end; each message names the repository, issue, station and start time (`started at`, in Unix seconds, as in the page's
  address), and nothing the agent did. Only clearing the finished run's note waits longer.

Only the stations that run with the provider's API key are scanned: the test writer's `red` run, the implementer and the
product owner. Only they can have a feed **withheld** (its actions deleted, and the page says why), and only for them are
the key's forms masked. Every other station's feed is never withheld.

A feed is withheld when the credential scan refuses the station's answer or commits, or the key is found in one of its
output files. Only a run that returned a valid result is scanned. One that failed in any way, a timeout or an interrupt
included, is not, and its feed is kept. The scan does not examine the commands themselves. The check of output files
stops at the first file it refuses: if that is for another reason (not a picture, too large), a key in a later file is
not looked for and the feed is kept. If deleting a withheld feed fails five times, stderr says it may still be shown.

### Masking

Actions are masked before they are stored. **Masking works by pattern and cannot catch every secret. Treat the pages, and
Kiln's database, as able to contain one.** It replaces with `[redacted]`:

- the secrets Kiln knows for the job and, for the stations above, the provider key's forms, as they are when the agent
  starts;
- `sk-` keys, and any run of 32 or more of letters, digits, `.`, `_` and `-` that holds both a letter and a digit (so
  full commit ids and long dated file names are hidden too);
- GitHub (`ghp_`, `ghs_`, `gho_`, `ghu_`, `ghr_`, `github_pat_`), GitLab (`glpat-`), Linear (`lin_api_`, `lin_oauth_`),
  payment (`sk_live_`, `pk_live_`, `rk_live_`), Slack (`xoxa-`, `xoxb-`, `xoxp-`, `xoxr-`, `xoxs-`), npm (`npm_`) and
  Google (`AIza`) tokens, AWS access key ids (`AKIA`) and JSON web tokens;
- the body of a private key block;
- the value of a `Cookie:` or `Set-Cookie:` header;
- the value given to a name or long flag containing token, secret, key, password, passwd, passphrase, credential or auth,
  or having `pass`, `pwd` or `sig` as a whole part (`DB_PASS`, `--db-pass`, `?sig=`, also `PGPASS`): `NAME=value`,
  `"key": value`, `config["key"] = value`, `--password value`. `PWD` and `OLDPWD` are left alone, being directories. Words such as `Bearer` hide
  what follows them;
- the password in `curl -u user:password` and `curl -U user:password` or `--proxy-user` (a value over 1 KiB is hidden
  whole), and in `scheme://user:password@host`.

Known to stay visible:

- short options of other programs: `mysql -p`, `sshpass -p`, `redis-cli -a`, `docker login -p`, `lftp -uadmin,password`,
  and a password attached to bundled curl flags (`curl -suabu1:1234`);
- `-pass pass:...`, and a cookie given to curl as `-b name=value` or `--cookie name=value`;
- a secret set by a command that puts a space between name and value: `git config user.password ...`,
  `npm config set ...:_authToken ...`, `ALTER ROLE x PASSWORD '...'`;
- a name that runs `pass` or `pwd` into another word (`DBPASS=`), an upper-case `PWD=`, and `author_pass: value`;
- a secret that nothing announces: in a webhook address, piped or positional (`echo hunter2 | docker login
  --password-stdin`, `vault login s.abc123`), or written as plain text in a heredoc;
- an unannounced value that is short or letters only, `curl -u` with digits for both user and password, and a key split by
  `/` or `+` into pieces under 32 characters;
- `AUTHORITY => value`;
- a password in an address that reads like a port and path (`https://user:12/ab@host`);
- the rest of a value after a space in `PASSWORD=${X:-a b}`, or after a comment or `case` inside `$(...)`;
- a provider key replaced while the run is going (only the value known at its start is matched).

Security:

- Loopback only; the `Host` and `Origin` headers are checked, and a request with another one is refused.
- GET, and the one `POST` that [pauses or resumes a project](#pausing-a-project); the answers are text only.
- The one write is to `project_pauses`. It needs no token: the `Host` and `Origin` checks stop web pages, not programs.
  **Any program on this machine can send the request**, and so pause or resume a project.
- The details of hidden tests are behind a separate bearer token, kept in `hidden_token_file` (mode 0600, refused
  otherwise). Leave the key out to turn them off. The page holds the token in memory only, never in storage or a URL.
- Never tunnel or forward the port, and never log the token.

Health lists each repository's last recording without read errors. It reads the daemon's own records: when it started and each
loop's last run and sweep, one for each product (`merge (Cityloom): ...`), the wake-ups not yet done
(the queue, each saying its product), and when each webhook source was last heard. Until a daemon has started on the database those three show
as not recorded. Providers' limits are not stored yet and always show as not recorded. Judging runs and hidden-test
reports show as unavailable until a source is wired. Its last panel lists the ten newest intake, plan and merge passes together,
newest first, each with its counts (an intake pass from before the plan loop also says how many it planned).

The titles, states and pull requests of issues come from the store's new nullable columns. Rows written before those
columns existed show their keys only.
