# Kiln

Kiln is the software factory's coordinator, written in Rust. It is a Cargo workspace of its own, in a repository of its own.

- `kiln-core`: the library, including the placement function (the factory README's "Where an issue is").
- `kiln-runtime`: the loops' command and daemon, `kiln-runtime`.

Phase 1 is shadow mode only. Kiln reads what the factory reads and says where it thinks every issue is, so that its
answers can be compared with `/factory`. It runs none of the factory's loops and changes nothing outside its own
database. The factory itself is unchanged: its skills still run the line. The design is a local document kept by the
owner; it is not in the repository.

## Build and test

Run these at the repository root (CI, `.github/workflows/ci.yml`, runs the same):

```
just test
just format-check
just lint
just build-wasm
```

Note: on a Mac whose default rustup host is x86_64, prefix them with `RUSTUP_TOOLCHAIN=stable-aarch64-apple-darwin`.

## Set up

1. Copy `deploy/kiln.example.toml` to a private path outside the repository, for example `~/.config/kiln/kiln.toml`.
2. Create a read-only Linear API key and save it in a file with mode 0600 (`chmod 600`); set `tracker_token_file` to that
   file. Never paste the key into a chat, an issue, a commit or a command line. Kiln refuses a token file whose mode is
   not 0600. The tracker keys were renamed: `linear_token_file`, `linear_project_id`, `[hooks] linear_secret_file` and
   `linear_org` are still read as the old names of `tracker_token_file`, `tracker_project_id`, `tracker_secret_file` and
   `tracker_org`, and `[hooks] github_secret_file` as that of `code_host_secret_file`; setting both names of one key is
   refused.
3. Set `allowed_authors` (the Linear user ids whose comments count as a person's; at least one. Find yours by sending
   `{ viewer { id } }` to the Linear API with your read-only key, never pasting the key anywhere), `db_path`, and the product's projects. Without a `[workspace]`, list each Linear project by hand under `[[projects]]`
   (`name`, `tracker_project_id`, `team`, `paused`). A `[[products]]` entry needs a `[workspace]` and at least one
   `[[products.repos]]` (see [Products and repositories](#products-and-repositories)); with it every project of the product's Linear `team` gets a
   loop, found in Linear each time a pass starts (a new one runs at once), and `paused_projects` lists, by name, those that
   must not start new steps. The factory's own settings (`config.json`, the station prompts and the
   merge scripts) are in the folder `factory_dir` names, outside every checkout; this repository carries CityLoom's in
   `factory/cityloom`. Its `scripts/` also hold the gates (`gate.py`) and the app capture (`capture-app.sh`): Kiln runs
   them from there, on the host and, mounted read-only at `/opt/kiln/factory`, in the gate and app sandboxes. `gate.py`
   is told the main checkout (`--main`) and reads CI's rules (`scripts/ci/`) there, never in the branch.
4. Build the sandbox images, make the secret files and fill in `[sandbox]` (see below).
5. Give `gh` a GitHub token for this run: `export GH_TOKEN=$(python3 /path/to/factory_dir/scripts/app_token.py)` (run
   from the served repository's root; the token lasts about an hour).

### Setting up the sandboxes

Kiln's stations and gates run in Docker containers (Docker Engine 28 or newer; Kiln refuses an older one). A container is on an internal Docker network
of its own work item, with no route out: it reaches the package registries and the model provider only through Kiln's proxy,
which asks a policy (OPA) about every request. Kiln starts the proxy, OPA and a shared Postgres itself (`kiln-proxy`,
`kiln-opa`, `kiln-postgres`) and keeps them running. No sandbox holds a model credential: a station's Claude gets
`http://kiln-proxy:3129` as its base URL and a placeholder for the key, and the proxy puts the real key in.

1. Build the toolchain image every sandbox runs, from the served repository's main checkout (it reads Bazel's version
   in `.bazelversion` and Playwright's in `tests/e2e/package-lock.json`). It holds Bazel, the C toolchain, `just`, Node,
   Chromium and Claude Code; Bazel fetches compilers and crates itself. Kiln pins the sha256 of each Bazel release it
   installs (today 9.4.0, on arm64 only), so another version or another architecture stops the build until its hash is in
   the `Dockerfile`. Build the image again after the `Dockerfile` or one of those versions changes; until then, a sandbox
   refuses to start. `[sandbox] image` names the tag (default `kiln-toolchain:3`):

   ```
   crates/kiln-runtime/sandbox/build-image.sh /path/to/cityloom kiln-toolchain:3
   ```

   Gates and the code flow's stations run from a warm image (`kiln-warm:<key>`) that Kiln builds on top of it from a commit
   of the served repository's main, with that commit's dependencies already downloaded (about 20 GB each; the two last used
   are kept). The first job after a change of those files builds it, which takes tens of minutes.

2. Build the proxy's image from the commit the `kiln-runtime` you run was built from. It is tagged `kiln-proxy:<commit>`, which
   is the version that `kiln-runtime` looks for, so build it again with each new build:

   ```
   crates/kiln-runtime/sandbox/build-proxy-image.sh
   ```

   Before you replace the binary that a daemon runs, stop the daemon and wait until its gates have ended
   (`pgrep -fl 'kiln-runtime (daemon|gate-sandbox|implement)'` prints nothing). A gate is a process of its own that runs the
   binary as it is on the disk, so a new one under an old daemon gives two versions at work, and each makes the other's
   `kiln-proxy` again, which takes the running sandboxes' access away.

3. Make three secret files, each on one line and usable only by you (mode 0600 or 0400; Kiln refuses others). The first is the
   provider's API key: paste it into the file with an editor, never on a command line. The other two are random values that
   only Kiln uses. Make `db-secret` once and keep it: the database's passwords are derived from it. These commands make only
   the files that are missing:

   ```
   S=~/.config/kiln/secrets
   install -d -m 700 "$S"
   [ -e "$S/api-key" ] || install -m 600 /dev/null "$S/api-key"          # then paste the key with an editor
   [ -e "$S/proxy-admin-token" ] || (umask 077; openssl rand -hex 32 > "$S/proxy-admin-token")
   [ -e "$S/db-secret" ] || (umask 077; openssl rand -hex 32 > "$S/db-secret")
   ```

4. Fill in `[sandbox]` in `kiln.toml` with those paths and `policy_dir` (`crates/kiln-runtime/sandbox/policy`, or a copy of it that
   you edit). The table is required while `[implement]`, `[intake]` or `[ideate]` is enabled, and any command that makes a
   sandbox refuses without it.

Before stations run, Kiln checks the isolation of a sandbox made like theirs: no credential folder, main checkout, token, SSH
agent, `sudo` or Docker socket in it, and no way to the host, to an outside name or to an outside address.

What to know:

- **The source repository's git config must hold no credentials.** The repository is mounted read-only, so a sandbox can read
  its `.git/config`. Kiln refuses a remote URL with a user name or password in it. It does not look at `url.*.insteadOf` or
  `pushInsteadOf`, `http.*.extraHeader` or `credential.*`: keep credentials out of those yourself.
- **One Kiln daemon per Docker host.** Two daemons would treat each other's service containers, networks and database roles as their own.
- **A sandbox's `DATABASE_URL` can show up in its output**, password included. The password works only on Kiln's internal
  Docker networks, and only for that work item's databases.
- **The statement timeout is only a default.** Code in a sandbox can lift it for its own role. The limit that holds is the
  role's number of connections (`db_connection_limit`).
- **The live tests.** `cargo test -p kiln-runtime -- --ignored --test-threads 1` proves all of this on real Docker, with a
  made-up key and a stub for the provider. Stop the daemon first and remove `kiln-proxy` and `kiln-postgres` (`docker rm -f`;
  the database's volume stays): the tests use those names, and refuse to start while something has them.
  The gate job and the station run among them need `CITYLOOM_ROOT` (a checkout of the served repository, else they are
  skipped), and leave its warm image behind.
- **The policy decides which hosts a sandbox may reach**, by `registries` in its `data.json` (which has `github.com` and
  `gitlab.com` too). The `registries` of `kiln.toml` allow nothing: Kiln only proves, from inside the sandbox, that the first
  of them answers. To add a host, add it to `data.json`.
- **A changed policy** is taken up by the next pass or gate, which makes `kiln-opa` again; until OPA answers, a few seconds, the
  proxy refuses every request, so change it between runs. A policy file that cannot be read stops Kiln from making sandboxes.
- **A changed API key** is not taken up by itself: the proxy reads the key when it starts. Correct the file, then run
  `docker restart kiln-proxy`, between runs: a restarted proxy knows no sandbox, so a station or gate that is running loses its
  access. The next pass registers the sandboxes again.
- **Logs.** `docker logs kiln-opa` has every decision of the policy, and `docker logs kiln-proxy` says when the policy could not
  be asked (at most a line a minute). Docker keeps the last 250 MB of each service's log and 30 MB of a sandbox's, and drops a
  container's log when the container is made again: copy what you want to keep.
- **Quotas.** The policy limits each work item's provider tokens per day and each container's requests per hour
  (`data.json`). When Kiln opens the registries to a sandbox, it proves that they answer, and those requests count too.

## Run

Both commands take `--config <kiln.toml>` (required) and `--root <repository>` (the served repository's
checkout; default `.`, the current folder). Run them from the repository root, or pass `--root`.

```
cargo run --release --manifest-path /path/to/kiln/Cargo.toml -p kiln-runtime -- shadow once --config ~/.config/kiln/kiln.toml
```

`shadow once` reads Linear (once per configured team, so issues in other projects or in none are seen), GitHub (through
`gh api`) and each issue's git worktree. It places every issue in the intake, fallback, working and review states, and
every issue in the done state updated in the last 7 days (it may be waiting for its deploy). It prints a status table
shaped like the factory's `Factory status`: a header (headed `Kiln shadow`), the `In flight` and `PRs open` counts,
then one row per issue with its `Loop` and `Where`. Below the table it may list issues that are in no configured project
(the person places them), each project or team that could not be read, and each issue that could not be read
(`<issue>: <why>`; that issue has no row, the others do). It exits 1 when any project, team or issue could not be read,
otherwise 0.

`shadow compare <status.md>` does the same pass and compares each issue's loop with a saved `Factory status` table. To
save one, run `/factory` and copy its `Factory status` output (the header, the counts and the table) into a file, for
example `status.md`; compare reads the table's `Issue` and `Loop` columns. Then:

```
... -- shadow compare status.md --config ~/.config/kiln/kiln.toml
```

## What it writes

Only its own SQLite file, at `db_path` (its folder is created if missing). Each pass records the decisions there; nothing
reads them back to place an issue, so deleting the file changes no placement. Shadow mode writes nothing to Linear
or GitHub, and nothing to git in the repository it is pointed at. With a `[workspace]` (see
[Products and repositories](#products-and-repositories)) shadow mode and the other single-repository commands first clone the
paired repository if it is missing and fast-forward the managed clone. The Linear key is read-only.

Kiln's own HTTPS clients (Linear, the deploy loop's site probe, SonarCloud) trust the built-in Mozilla list of roots.
Behind a proxy that re-signs HTTPS, set `SSL_CERT_FILE` to a PEM bundle that holds the proxy's root (and the public roots
you still need): its certificates then replace the built-in list, as OpenSSL reads that variable. A variable that names
no readable file, or a file with no certificate, leaves the built-in list. `git` and `gh` read their own settings.
The sandboxes' proxy, which calls the model provider, runs in a container that Kiln gives no such variable: it trusts the
built-in list.

## Products and repositories

By default Kiln works on the one repository named by `--root`. A `[workspace]` section lets a `[[products]]` entry list the
GitHub repositories its Linear team ships from, so several products can work in several repositories from one Kiln:

```toml
[workspace]
dir = "/srv/kiln/workspace"

[[products]]
name = "Cityloom"
team = "Cityloom"

[[products.repos]]
repo = "alandovskis/cityloom"
site = "https://cityloom.app"

[[products.repos]]
repo = "alandovskis/cityloom-site"
site = "https://site.example.com"
```

- `dir` is an absolute path. A product needs a `[workspace]` and at least one repository (`repo`, `owner/name`); both are
  refused without it. `[[projects]]` entries cannot be combined with `[workspace]`; list a team's projects by team. The old
  `[[teams]]` section is refused, with a hint to rename it. A repository belongs to at most one product, and a Linear team to at
  most one product.
- The first repository a product lists is its **primary**. The intake and plan loops run once per product, in the primary's
  clone only, for every issue of the product's team. A failed primary clone means no intake or plan that pass, with one `skipped` line
  on stderr; the other repositories' implement, merge and deploy loops still run.
- For a product of several repositories the planner's plan must start with the line `Repo: owner/name`, naming one of the
  product's repositories (matched in any case). A missing or foreign one goes back to the planner once, then the issue is handed
  back. A single-repository product needs no line, and an older plan with no line belongs to the primary. The implement, merge
  and deploy loops run once per repository, and each takes only the issues whose plan names it.
- An issue whose newest counting plan names a repository the product no longer lists is skipped by every repository's loops,
  with one `<issue>: skipped, its plan names a repository that is not one of the product's` line on stderr per pass. To
  recover, have an allowed author post a new plan comment: the header line `**Factory · plan**`, a blank line, then
  `Repo: owner/name` naming a listed repository as the plan's first line, then the plan. The newest counting plan wins.
- `shadow once` and the status table, run in a secondary repository, list the whole team's issues without plan routing.
- `site` (an `https://` address) is set on the repository entry: it is what the deploy loop probes after a deploy of that
  repository. A repository with no `site` is refused by the deploy loop with a line saying so, and the other repositories still
  run. `site` needs `[workspace]`: without it the deploy loop probes `https://cityloom.app`.
- The layout under `dir`, per paired repository, is `<dir>/<owner>/<repo>/main` (Kiln's own clone) and
  `<dir>/<owner>/<repo>/worktrees` (issue worktrees, integration, scratch and logs). Each repository's
  `config.json` (in its `factory_dir`) must keep `"worktrees": "../worktrees"`.
- Kiln makes the clone itself with `git clone https://github.com/<repo>.git` and runs `git fetch --prune origin` in it before
  each pass, then fast-forwards it (`git merge --ff-only origin/<branch>`) so the configuration and gate scripts
  it reads are current. A clone that is detached, has uncommitted changes, cannot fast-forward or is not the top of its own git
  checkout is refused (that repository is skipped). Both use the host's git credentials, so set them up once, for example with `gh auth setup-git`. A clone whose
  `origin` is another repository is refused. Kiln never deletes or resets anything in a clone.
- In workspace mode `--root` is ignored by the loops (`merge once`, `deploy once`, `intake once`, `plan once`, `implement once` and
  `daemon`), which run once per repository, except that intake and plan run once per product, in its primary's clone. A repository whose clone fails is skipped with a line on stderr; the pass
  is refused only if every repository failed.
- The single-repository commands `shadow once`, `shadow compare`, `station run triage`, `triage compare` and `merge clear`
  take `--repo <owner/name>`. It is optional when the workspace has one repository and required otherwise. Without a `[workspace]` `--repo` is refused.
- Each repository's `config.json` is read from its `factory_dir`. The loop switches (`[deploy]`, `[intake]`, `[plan]`, `[merge]`
  and `[implement]` `enabled`) are in the one `kiln.toml`, so they apply to every paired repository alike.
- The webhook receiver accepts deliveries for every paired repository, and the daemon serves all of them. `daemon status`
  and `daemon check` print one section per repository, and exit 1 with a `FAIL` line for each paired repository that could not be cloned or loaded. The receiver learns a Linear project created after start-up only at
  the next daemon start; the sweep still covers it.
- Per-repository `[runner]`, sandbox and Sonar overrides do not exist yet: those settings stay global.

## Running the triage station

`kiln-runtime station run triage <ISSUE> --config <kiln.toml> [--root <repository>]` runs the triage station on one Linear
issue; `kiln-runtime triage compare --config <kiln.toml> [--limit N] [--root <repository>]` runs it on the most recent N
(default 10) issues that carry one of the factory's three feasibility labels and prints, per issue, Kiln's verdict
next to the session's label and `agree` or `DISAGREE` (`AMBIGUOUS-LABELS` for an issue with two of the labels, which is
skipped; `FAILED` for a run that failed). The labels are read from the factory's `config.json`, and the session's
verdict (its labels and its `**Factory · ...**` comments) is never shown to the station. That hides every
`**Factory · ` comment, including a handed-back question that a person's reply answers, so some `DISAGREE` lines may be
artefacts of the hidden context.

- Both need the `[runner]` section of `kiln.toml` (every key, including `source_remote`, the git remote of the
  coordinator's disposable clone at `source_repo`), the `[sandbox]` section, and Docker. Each run first refreshes
  that clone, runs the sandbox self-check (a failed check exits 2 before any station sandbox is made) and removes stale
  `kiln-` sandboxes.
- Exit codes: 0 the verdict was printed (for `compare`, every run finished), 1 a run failed, 2 refused (configuration,
  an issue that cannot be read from Linear, a failed source refresh, a failed self-check, usage), 130 stopped by Ctrl-C or
  SIGTERM (the running station is stopped and its sandbox removed first). `source_remote` may not carry a user name or
  password (`https://user:token@...` is refused). The verdict and the attempt id go to stdout; progress and reasons to stderr, never the prompt.
- The runner is read-only: it writes nothing to Linear or GitHub (the Linear key is only used to read), and only a row
  per run to Kiln's own database. Stations that write are plan 2c. The old `/factory-triage` skill stays the owner of
  triage.

## Reading the output

`shadow compare` prints, in this order:

- `Project <name> could not be read: <why>` for each project it could not read;
- `Issues in both: N`;
- `<issue>: Kiln says <loop>, the factory says <loop>` for each loop disagreement;
- `Only in Kiln: ...` and `Only in the factory's table: ...`, which are informational (the factory's table also lists
  issues closed in its run);
- a closing line: `No issue differs in its loop.`, `The two sides share no issue, so nothing could be compared.` or
  `Nothing to compare.`

Exit codes:

- 0: success: no project, team or issue read error; for `compare` also no loop disagreement, and at least one issue in
  both (or nothing on either side).
- 1: a project, team or issue read error (`once` and `compare`; the output is printed first); for `compare` also a loop
  disagreement, or no issue in both although one side has some.
- 2: the command failed before it could report: bad arguments, a configuration problem (each listed on its own line), an
  unreadable status file or token file, or a store error. The message is on stderr.

## Running the deploy loop

`kiln-runtime deploy once [--apply] --config <kiln.toml> [--root <repository>]` runs one pass of the deploy loop (the
`factory-deploy` skill's job).

- Without `--apply` it is a dry run. With `--apply` it acts, and refuses (exit 2) unless the configuration has
  `[deploy] enabled = true` (default off); a `[deploy]` section with a bad key refuses too. The daemon's live deploy
  runs need the same key.
- `[deploy] timeout_minutes` (default 120, 1 or more) is how long after a merge its deploy may take to appear and finish;
  a run still going or missing after that is a failed deploy. `[deploy] file_fix` (default true) is the off switch for the
  fix a failed deploy gets (see "A failed deploy"): with `file_fix = false` no fix work item is filed, waited for or used to
  close a batch, and a failed deploy is handed back and held as it was before. Any other key in `[deploy]` is refused.
- Schedule it with `deploy/kiln.deploy.plist.example`.

### A failed deploy

A failed deploy hands its work items back as before: each gets the label `linear.labels.deployFailed`, the record
`**Factory · handed back** (deploy)` with the reasons, and a move back to the working state. The merge loop then
dispatches nothing while a merged work item carries the label; a person clears it by removing the label. No stop is
recorded for a deploy failure.

The deploy loop also files **one Urgent fix work item** for the batch: priority Urgent, in the intake state, so it goes
through the whole line (triage, plan approval and the rest) like any work item, related to every work item of the batch. Its
title names the merge commit and the batch's first work item, and its description lists the batch and why the deploy failed.
The loop finds an earlier filing by title and relation, so a rerun or another pass files it once. It then posts
`**Factory · deploy-fix** <fix identifier>` on each work item of the batch.

The record is what stops a second filing: it is posted on every work item the fix is related to (and on the first of the batch
if a relation failed everywhere), and a relation that failed is retried on the next pass, with the failure named in the pass's
errors. A pass that stopped between the hand-back and the fix files the fix on the next pass, but only when the hand-back is
less than 24 hours old: older failures are not fixed retroactively.

When a work item has that record and the fix is Done in the tracker **and has its own trusted `deployed` record** (the fix went
out through the line), the loop removes the `deployFailed` label, posts on the work item
`**Factory · deployed** <the fix's run> (with the fix <fix>)`, moves it to Done, removes the feasible label and removes its
worktree. A closed work item is never closed with its fix twice. A fix that is Canceled (or any closed state other than Done),
that cannot be found, or that is Done with no `deployed` record of its own (closed by hand) leaves the batch for a person and
says which in the pass's errors; it is never closed silently. A fix whose state cannot be read waits for the next pass.

**A failed Deploy job leaves `main` red, and the fix cannot merge by itself.** After a failed Deploy job (not a failed site
check, and not a timeout) the newest Postsubmit run on `main` is red. The merge loop, and step 7.1 of the integrate
runbook, refuse to merge on a red `main`, so the fix's integration pull request is refused too, whoever cleared the label.
A person has to do one hand step: merge the fix's pull request by hand and push, or, when the failure was transient, re-run
the Postsubmit workflow until it is green. A failed site check or a timeout leaves the run green and needs no such step.
The smallest safe rule for a future change, not built: accept a red newest run only when its head sha is the failed
batch's merge sha, every merged work item not yet deployed has a `deploy-fix` record naming an open fix, and the dispatch
then holds only that fix's pull request (not a batch built from others).

A person clears a failure by removing the `deployFailed` label. The merge loop then counts that work item as an acknowledged
failure, not as a merge waiting for its deploy (see "Running the merge loop"), so approved batches, the fix among them, may
merge once `main`'s newest Postsubmit run is green. The deploy loop, finding the failure cleared and no run on `main` yet that
carries the merge, waits (`waiting for a run after the cleared failure`) instead of handing the batch back again; the run of
the fix that follows is the one that deploys the batch, and its `deployed` record names both runs.

### The loop switches

Each loop is switched on by `enabled = true` in its own section of `kiln.toml`. **Kiln does not read
`owners.json`**: setting an owner to `"skill"` there does not stop Kiln. To hand a loop back, set its
`enabled` to false (or unload its job), between passes. The served repository's skills may still read the file, so
before enabling a loop here, make sure its skill stands down, or both will act. When upgrading, add `[deploy]
enabled = true` to keep deploying: a configuration without it refuses `--apply` and the daemon skips the deploy loop.
Likewise add `[plan] enabled = true` beside `[intake] enabled = true` to keep planning: the intake pass no longer plans,
and without the plan loop a feasible work item waits in the working state unplanned.

## Running the intake loop

`kiln-runtime intake once [--max <N>] [--dry-run] [--project <id>] [--issue <KEY>] --config <kiln.toml> [--root <repository>]`
runs one pass of the intake loop (the triage half of the `factory-intake` skill's job): it takes the issues the queue
returns, runs the triage station on them in a sandbox and posts the `**Factory · ...**` records, labels and state moves
to Linear. A feasible issue gets the feasible label and moves to the working state, where it waits for the plan loop
(below); the intake pass never runs the planner.

- It is **live by default**. It refuses (exit 2) unless the configuration has `[intake] enabled = true`. This differs
  from `deploy once`'s `--apply` on purpose: the switch is the guard. It stays off until the person turns it on for the
  first watched pass.
- `--max N` takes at most N new issues in the pass, every issue taken counting, handed back or not (issues a stopped pass left half triaged are finished first and do not count).
- `--dry-run` does not need `[intake] enabled`. It writes nothing (no Linear write, no database row), takes
  no lock and runs no station; it prints what a pass would do.
- `[intake]` in `kiln.toml` (see `deploy/kiln.example.toml`): `enabled` (default off). It does not turn the plan loop on. The live pass also needs the `[runner]` and `[sandbox]` sections and Docker, as the station commands do.
- A lock file `intake.lock` beside the database keeps two passes from running at once; a pass that finds it held prints
  `another pass is running` and exits 0. Each live pass records a row in the database's `intake_passes` table.
- Exit codes: 0 the pass finished (or another pass holds the lock), 1 an error stopped part of the pass (the report is
  printed first), 2 refused (`[intake]`, the configuration, the allowed writer, the sandbox self-check, a failed
  source refresh, usage), 130 stopped by Ctrl-C or SIGTERM (the running station is stopped and its sandbox removed).
- A station failure writes nothing to Linear for that issue.

Before switching the owner to `"kiln"`, check that no issue sits between triage and plan (a `**Factory · triage:
feasible**` record written by the skill, with no `**Factory · plan**` yet): Kiln reads the record's three sections,
and one the skill wrote at that stage fails "the feasible record cannot be read" on every pass. It fails closed (nothing
is written for that issue), but the pass exits 1 each time until a person plans the issue or removes the record. Let the
skill finish those issues first.

A pass whose API key the provider refuses, or that reaches Claude's usage limit, stops at that issue (nothing is written
for it, the rest of the pass is skipped) and exits 1; its row says `Claude login failed` or `Claude limit reached`. For a
refused key, correct the file `[sandbox] api_key_file` names, then run `docker restart kiln-proxy` between runs (the proxy reads
the key only when it starts, and a running station loses its access).

First live pass: run `--dry-run`, then set `[intake] enabled = true` and run `--max 1`, watched. A failure
there is a bug to fix, not a reason to post. Roll back by setting `enabled = false` again, between passes.

## The `tests` flow is off

It stays off until it can prove tests under Bazel: its proof puts faults into the code with cargo-mutants, which needs a
Cargo manifest. An issue that triage judges to be of this flow (it asks only for tests) is labelled for review instead,
with a comment saying why, and the plan and implement loops hand back, the same way, one that is already marked.
`gate.py` has no `tests` or `faults` gate. What this guide says of the flow elsewhere describes code that is not reached.

## Running the plan loop

`kiln-runtime plan once [--max <N>] [--dry-run] [--project <id>] [--issue <KEY>] --config <kiln.toml> [--root <repository>]`
runs one pass of the plan loop: for every issue in the working state that carries the feasible label, waits on no person
and has a counting feasible record but no plan, it runs the planner station in a sandbox, checks the plan and posts the `**Factory · plan**` record, or hands the issue back. It reads the queue's working
state only and takes no new issue.

- It has its own switch: live by default, it refuses (exit 2) unless the configuration has `[plan] enabled = true`,
  whatever `[intake]` says. The two loops are turned on and off apart, so planning can be held while triage goes on (the
  triaged issues wait in the working state) and the other way round.
- `--max N` plans at most N issues in the pass, each one asked of the planner counting, posted or handed back.
  `--project` and `--issue` restrict it as they do intake.
- Each pass also does two jobs for the delivery line, before and after the planning (see "The delivery line"): it
  releases the wait labels of work items a person moved out of `Handed Back`, and it sends the reminders of `[notify]`. A plan
  posted at or after `[plan] require_approval_from` moves the work item to `Plan Review` instead of leaving it in the working
  state. A dry run says which labels it would remove and sends no reminder.
- `--dry-run` does not need `[plan] enabled`. It writes nothing, takes no lock and runs no station; it prints `would
  plan` for each issue a pass would plan.
- A lock file `plan.lock` beside the database keeps two plan passes from running at once; it is not intake's lock, so a
  plan pass and an intake pass run side by side. Each live pass records a row in the database's `plan_passes` table and
  prints the `Kiln plan · last pass ...` status line. It also records a loop run (phase `plan`, in `loop_runs`) for each
  issue it planned, handed back, failed to plan or stopped on, its one task `plan` or `hand back`; a pass with no such
  issue records one finished run of item `pass`. The workbench's Plan column shows the newest. An intake pass records its
  runs the same way, phase `intake`, its task `triage` or `hand back`.
- It runs once per product, in its primary's clone, and needs what the intake pass needs (the `[runner]` and
  `[sandbox]` sections, Docker). Its exit codes are intake's, with `[plan]` as the switch named in a refusal; a Claude login
  error or limit stops it the same way.
- The daemon runs it when `[plan] enabled` is true. Linear's issue and comment deliveries wake it with intake and
  implement; `[daemon] deadline_plan_secs` (default 3600) is its deadline.

Schedule it with launchd (`deploy/kiln.intake.plist.example`, every 1800 seconds) or cron, for example:

```
*/30 * * * * cd /path/to/cityloom && GH_TOKEN=$(python3 /path/to/factory_dir/scripts/app_token.py) PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin /path/to/kiln-runtime intake once --config /path/to/kiln.toml --root /path/to/cityloom >> /path/to/kiln-intake.log 2>&1
```

Unproven until the first live pass (2b's live acceptance was skipped, and this is the first phase to run a model for
real): the `pkill` pattern on the `timeout ... claude` command line; Ctrl-C removing the sandbox; `timeout` in the
sandbox image; `claude --json-schema` accepting the triage schema and the planner's output shape; deny-glob and
compound-command behaviour; the Linear GraphQL fields for children and inverse relations;
Claude reaching the provider through the proxy with the real key (proven with a stand-in for the provider). A denied call
never runs and is noted in the run's `station_attempts` row; the run is judged by its answer.

## The delivery line: what a person does at each status

Stage 1 of the delivery line (`docs/superpowers/specs/2026-12-28-delivery-line-stage-1-design.md`) puts a status on the board
only where a person acts. Everything else is a place that `place` derives from the records, the worktree and the pull
request, so the tracker shows the working state while the line works.

```json
"linear": { "states": { "planReview": "Plan Review", "handedBack": "Handed Back" } }
```

- **`linear.states.planReview` and `linear.states.handedBack`** in the factory's `config.json`. Both are optional: without
  one, its feature is off and the line behaves as before (a hand-back is only a label and a record; a plan is never held).
  A blank or non-text value is a problem of the configuration. Create both states in the team first: the intake, plan,
  implement and merge passes check that a configured state exists and **refuse** (`the pass is refused: the team <team> has no
  state named ...`) before doing any work when it does not. Put them where you want them in the team's
  workflow; Kiln reads only the names.
- **The Linear API key must belong to a dedicated Kiln user.** Linear's history does not tell Kiln's own moves from a
  person's. Kiln never counts its own user (the key's `viewer`) as an approver, so with a person's own key that person's
  approvals and moves are not told from Kiln's: their approval of a plan is ignored. Give Kiln a user of its own, keep it
  in `allowed_authors` (its records must count), and approve with your own account.

### Plan Review

With `[plan] require_approval_from = "<RFC 3339 UTC time>"` set, a plan the plan loop posts at or after that time is held:
the work item moves to `Plan Review`, the person is notified (below) and nothing is built. Plans posted earlier, and every
plan when the key is absent, are not held. The implement loop checks again before it makes the worktree, so a pass killed
between posting a plan and moving the work item cannot let an unapproved plan through: it moves the work item to `Plan
Review` itself. A history it cannot read, or a configuration without `linear.states.planReview`, builds nothing and says why.

- **To approve a plan**, move the work item from `Plan Review` to the working state (`In Progress`). The plan is approved
  when the work item's latest move out of `Plan Review` went to the working state, was made after the plan was posted, and
  was made by a person in `allowed_authors`. A bot, an app, an actor Linear does not identify, a person not in
  `allowed_authors` and Kiln's own user never approve. The work item's creator may approve its plan. Only a person counts:
  nothing a station writes does.
- **To reject a plan**, move the work item from `Plan Review` back to the intake state. **Stage 1 has no re-plan path:** the
  plan loop does not plan again, so the same plan returns to `Plan Review` with a new notification. To change a plan, a
  person edits the issue or hands the work item back; the planner's output is not asked for again by a rejection.

### Handed Back

A hand-back posts `**Factory · handed back** (<station>)` with the reason on the first line of its text, sets the label for
the kind (`needsReview`, `needsSetup` or `blocked`) and, when `linear.states.handedBack` is set, moves the work item to
`Handed Back`. The label stays an authority: a work item handed back before the status existed, or handed back by the skills,
keeps waiting by its label. A triage finding is a hand-back with the reason `triage` (for new work only; work items already
labelled keep their label and state). A work item already on main is never handed back; a failed deploy keeps its own rules
(see "A failed deploy").

- **To resolve a hand-back**, move the work item out of `Handed Back` to the state you choose (or to Cancelled), after
  answering what the record asks. The plan loop's sweep then removes the wait labels the hand-back added: only when a person
  in `allowed_authors` made the move, only labels added before it, and nothing when the history cannot be read.
- **The release is part of the plan loop's sweep, and so are the reminders.** `linear.states.handedBack` therefore needs
  `[plan] enabled = true`. CityLoom has the plan loop off today: either turn it on (it plans the feasible work items intake
  leaves waiting, so check there is nothing it should not plan), or leave `linear.states.handedBack` out, or remove a
  held work item's label by hand after moving it. With the status set and the plan loop off, a moved work item stays held
  by its label.

### Telling the person: `[notify]`

```toml
[notify]
owner = "you@example.com"
plan = "planner@example.com"      # optional: a person for one gate instead of the owner
pull = "reviewer@example.com"
handback = "triager@example.com"
escalate_after_hours = 4
escalate_max_reminders = 3
```

When a loop moves a work item into `Plan Review`, `In Review` or `Handed Back` it assigns the work item to the gate's person
if it has no assignee, and posts a comment that mentions them (`@[name](id)`); a work item already assigned to someone else
keeps its assignee, who is mentioned too. People are Linear users named by email, and the email is resolved to a user on first
use: a wrong or ambiguous email shows as a notification failure in the pass's errors, not when the settings are checked.
A notification follows the move it tells of and never fails it.

- **Without `[notify]`, nobody is told and nothing changes.** With it, a plan or pull request gate that has no person (no
  `owner` and no key of its own) hands the work item back with the reason `no person configured`. Unknown keys are
  refused, and a `[notify]` with a problem refuses the loops that notify.
- **Reminders.** A work item that has waited `escalate_after_hours` (default 4) in one of the three states is mentioned
  again with `**Factory · reminder** (<state>)`, then once each period after the last one, at most `escalate_max_reminders`
  (default 3) times for one stay. The time in the state is read from the work item's history, so a restart does not reset it.
  A work item whose history or comments cannot be read is skipped, never reminded on a guess.
- **Who sends them.** The plan loop's sweep (so `[plan] enabled` must be on), and `kiln-runtime notify once [--dry-run]
  --config <kiln.toml> [--root <repository>]` by hand: it takes `notify.lock` beside the database, prints one line per work
  item reminded, skipped (with the reason) or failed, and exits 0 (1 when a reminder failed, 2 when refused). A dry run
  sends nothing.

### The walkthrough

After the review passes and the evidence is captured, and before the work item moves to `In Review`, the implement loop runs
the **walkthrough** station (prompt `<factory_dir>/agents/walkthrough.md`; a read-only sandbox; `[runner.stations.walkthrough]`
overrides its model, memory and timeout). It reads the diff, the plan and the issue and writes: what changed, in what order to
read it, and where the evidence is. Kiln posts it as a comment on the pull request (its first line is `walkthrough for
<head sha>`), then records `**Factory · walkthrough** \`<head sha>\`` on the work item. The record is the gate: a work item
does not move to `In Review` until a trusted walkthrough record names the pull request's current head, so a new push makes it
stale and the next pass writes it again. The text is redacted for secrets and held to 60,000 characters (a pull request
comment holds 65,536); a walkthrough the station cannot give is a hand-back like any station's. A pass killed between the
comment and the record posts the comment again: one duplicate comment, never a second record. The prompt names no language
and Kiln checks and translates none: the text is as the station wrote it.

### Before this binary replaces the live loops

- **It changes the live merge and deploy loops at once**, whatever the new settings say: a red batch is bisected instead of
  handed back whole; a failed deploy files an Urgent fix work item in the intake state; a failure a person cleared makes the
  deploy loop wait. The off switches are `[merge] bisect_max_runs = 0` and `[deploy] file_fix = false`. Set them before the
  first pass if the old behaviour is wanted while the new one is watched.
- **Check CityLoom's real `kiln.toml` for stray keys** in `[merge]`, `[deploy]`, `[plan]`, `[notify]` and `[budget]`. Unknown
  keys there are now refused (`merge.<key> is not a setting of the merge loop`, and so on), which stops that loop or command
  rather than ignoring the key. `[intake]` and `[implement]` keys are still not checked.

### Unproven until the first live pass

The new Linear reads and writes were built from Linear's public schema and its documentation, and have run only against
fakes. Watch each in a `--dry-run` and then a `--max 1` pass:

- `Issue.history` (the history reader of plan approval, label release, reminders and metrics): its fields `actor { id app }`,
  `botActor { id }`, `fromState`, `toState`, `addedLabels` and `removedLabels`; how a person, an integration and an app are
  told apart (a `botActor` is a bot, `app: true` an app, `app: false` a person, anything else unknown and never an approver);
  and the order of the nodes (read newest first, then sorted by time: equal times from different nodes may be misordered if
  Linear lists them oldest first).
- The mention syntax `@[name](id)` in a `commentCreate` body: Linear documents it for its Zapier integration; if the API shows
  it as plain text the person is still named and the work item still assigned, but not notified by the mention.
- `users(filter: { email: { eq: ... } })` to resolve a person, and `issueUpdate` with `assigneeId` to assign.
- `issueCreate` with `priority`, for the deploy's Urgent fix work item.
- `viewer { id }`, which names Kiln's own user so that it never approves.
- The metrics facts query and the wording of Linear's rate-limit answer (see "Measuring the line").
- The merge loop's and the deploy loop's behaviours with a real red batch and a real failed deploy.

## Running the ideate loop

`kiln-runtime ideate once [--max <N>] [--dry-run] --config <kiln.toml> [--root <repository>]` runs one pass of the ideate loop:
a read-only station reads the served repository and the team's issues (every state) and proposes new work, and Kiln
writes the proposals it accepts into Linear's `Proposed` state (`linear.proposed` in the factory's `config.json`),
which no loop reads. A person promotes a proposal by moving it out of `Proposed`, or refuses it by cancelling it:
a cancelled proposal stays in the duplicate check, so the loop does not propose it again.

- Each product is a pass of its own, in the clone of its primary repository, in the product's team. A proposal is
  filed under the Linear project whose topic it fits (the station names the project; an unknown or paused project
  files it with no project, and the pass notes it). Proposals that repeat an existing title (any state, folded for
  case and spacing) or each other are dropped.
- `[ideate]` in `kiln.toml` (see `deploy/kiln.example.toml`): `enabled` (default off), `max_open` (default 5: the
  most issues open in `Proposed` at once, so the loop stops when nobody reads them) and `interval_hours` (default 24:
  the daemon's least time between passes). Unknown keys are refused. `--max N` lowers the room for one pass, never
  raises it.
- The station's prompt is `<factory_dir>/agents/ideate.md`; `factory/cityloom` carries a copy of
  `deploy/ideate.agent.example.md`. The command refuses without it.
- It is **live by default** and refuses (exit 2) unless `[ideate] enabled = true`, `linear.proposed` is set and
  names a state of the team, the agent file exists, and the `[runner]` and `[sandbox]` sections are there and a
  sandbox passes the self-check. `--dry-run` needs neither `enabled` nor the agent file: it reads Linear, writes nothing, takes
  no lock and runs no station, and prints how many proposals are open and whether a pass would run.
- A lock file `ideate.lock` beside the database keeps two passes from running at once (`another pass is running`,
  exit 0). Each live pass records a row per product in the `ideate_passes` table.
- Exit codes: 0 finished (or the lock is held), 1 an error or a Claude stop (API key refused, limit reached; the remaining
  products are skipped), 2 refused, 130 interrupted.
- In the daemon the loop runs on the sweep when `[ideate] enabled` and `interval_hours` have passed since a pass last
  ended. Webhooks never wake it, and the daemon has no manual wake: run `kiln-runtime ideate once` to propose now (the lock
  keeps it apart from the daemon's pass). `[daemon] deadline_ideate_secs` (default
  3600) is its watchdog deadline. `kiln status` does not list it.

Unproven until the first live pass: `issues(includeArchived: true)` returning archived issues, which keeps old
cancelled proposals in the duplicate check; `claude --json-schema` accepting the ideate schema; the Linear `projectId` on
issue creation; the `Proposed` state lookup against a real team. Run `--dry-run`, then `--max 1`, watched.

## Capping what a work item spends

```toml
[budget]
max_tokens_per_work_item = 2000000
```

`[budget] max_tokens_per_work_item` (a whole number of 1 or more; no default, so the cap is off while it is absent) holds each
work item to a number of tokens. Unknown keys under `[budget]` are refused, and a `[budget]` that does not load stops every
command that runs a station, rather than letting them run without the cap.

- **What is counted.** The credential proxy adds every token the provider reports for a request (input, cache creation,
  cache reads and output) to the total of the work item the requesting container belongs to: the work item of a station's or
  a gate's sandbox. A container with no work item adds to no total. Ideation has no work item, so it has no cap and its
  tokens go to no total.
- **Per work item, for its lifetime.** The total is never reset by the hour or the day, survives a restart of the proxy, and
  is kept after the idle containers it was counted from are forgotten. It is in the proxy's usage file (`--usage-file`, in
  `[sandbox] state_dir`); a file written before the totals existed still loads, with every work item at 0. Tokens spent
  before the cap was switched on, or before the proxy kept totals, are not counted. A total is kept per work item for good,
  about 25 bytes each, with no pruning. Rolling Kiln back past this change leaves an older proxy that refuses to open a
  usage file holding `work_items` (it refuses unknown keys): delete that key, or the file, before starting it.
- **What happens at the cap.** Before a station's sandbox is made, Kiln asks the proxy how many tokens the work item has
  spent (`GET /work-items/{id}/usage`, which answers `{"tokens": N}` after the same admin token as the other routes, and 0
  for a work item it has not seen). At or above the cap the station is refused with `REFUSED budget: ...`, no sandbox is made
  and the work item is handed back: a `handed back` record whose reason is `budget` (the first line of its text), the
  `needsReview` label and, when configured, the move to Handed Back. This holds for every station that runs for a work item:
  triage, the planner (its plan and the tests flow's replan), the writer, the test-writers, the implementer, the reviewer, the
  evidence check, the walkthrough, the product owner and the merge station. Ideation has no work item. The one-off
  `kiln-runtime triage` command only reports the refusal. Without `[budget]` nothing reads the proxy.
- **When the count cannot be read** (the proxy is down), the station is refused with `REFUSED budget unreadable: ...`: Kiln
  does not start a station it cannot hold to the cap. That does not hand the work item back, for nothing says it is over;
  the pass reports the failure and the next one asks again.
  A proxy of another version than this Kiln is made again when Kiln starts its infrastructure, so it has the route; were one
  without it ever to answer, the route would be a 404 and the refusal this one, naming it.
- **Raising the cap.** Change `max_tokens_per_work_item` in `kiln.toml` and restart the daemon. The value applies to
  every work item, those already over it included, and there is no per-work-item override: raise the cap by what you want
  to give the one that is over. A work item that was handed back stays so until a person takes the `needsReview` label off
  it, or moves it out of `Handed Back` (the plan loop's sweep then removes the label); only then does the next pass start
  its stations again. Removing
  `[budget]` turns the cap off.

## Measuring the line: `kiln-runtime metrics`

```sh
kiln-runtime metrics --config kiln.toml [--root <repository>]
```

Reads the team's work items and each one's state and label history from Linear, prints a table per month and stores the
figures in `metrics_months` (one row per repository and month, replaced on every run) in Kiln's database, where the
workbench's overview card "Delivery" reads them. It reads the tracker only and writes nothing else; it takes no lock and
can be run at any time, also over past work before any switch is turned on, which is how the baseline is found. Exit 0
when it finished, 1 when a read or the store failed, 2 when it was refused (configuration, token) or misused.

- **Lead time**: from the work item's creation to its last move to Done (a reopened work item counts to its last Done), in
  the UTC month it ended in. Cancelled work items are left out. The table gives the median and the 90th percentile.
- **Human wait**: time in `Plan Review`, `In Review` and `Handed Back` as a share of lead time. Past work, which never had
  `Plan Review` or `Handed Back`, counts the time in `In Review` plus the time a wait label was on. The table's "Built line"
  and "Past work" columns, and the card, say how many of the month's requests each rule measured.
- **Change failure** (a share of deployed batches, as the PRD defines it): a batch is what the merge loop merges together and
  the deploy loop deploys together, and its identity is its merge sha, which each of its work items carries in its trusted
  `merged` record (only a work item's newest merge counts, so a reworked item's old merge is another batch). A batch is
  **deployed** at the earliest trusted `deployed` record of its work items, and **failed** when any of them has a trusted
  `handed back (deploy)` or `deploy-fix` record of that merge, or, once deployed, a valid bug related to one of them
  created from the deploy to 7 days after. A batch belongs to the UTC month it was deployed in; one that failed its deploy
  and was never deployed belongs to the month of its failure. **The denominator is those batches of the month** (deployed
  that month, plus failed and never deployed that month); a batch merged and not yet deployed is in no month. The rate is
  failed over that, a failed batch counts once however many work items carry the record, and a month with no such batch
  shows no rate (`-`; the card says "no deployed batch"). The table and the card show the batches too (`25% (1/4)`). Work
  items with no trusted `merged` record (past work) are in no batch. A valid bug carries the label `linear.labels.bug` of
  the factory's `config.json` and is not Cancelled. The key is optional: without it no work item is a valid bug (the failed
  deploy still counts). Add `"bug": "Bug"` under `linear.labels` to turn it on.
- **Hand-backs**: each trusted `handed back` record is one, in the month it was posted, with the first line of its text as
  the reason; a move into `Handed Back` with no record within 10 minutes is one too, with `no reason recorded`. The deploy
  loop and past work hand back with a label and a record and no move into `Handed Back`, so the records are what counts.
  The comments are read of every work item that is Done (its `completedAt`, or a move to Done) and of those whose
  history ever entered `Handed Back` or ever had a wait label (`deployFailed`, `needsReview`, `needsSetup`, `blocked`)
  added; the latter include a batch whose deploy failed and was never finished, which is not Done. A work item never
  Done and never handed back is not read, and neither is a Cancelled one.
- **Left out**: a work item that ended in the month but whose history could not be read is counted under "Left out" and
  does not enter any figure; the run exits 1 and names each on stderr.
- **A degraded run keeps what was stored**: if Linear rate limits the run (HTTP 429 or a `RATELIMITED` answer) it stops, and
  if more than 10% of the work items that are not Cancelled could not be read (history or comments, any cause) it stops
  after reading; either way nothing is stored, the figures stored before are kept, and it exits 1 and says so. Up to 10% it
  stores, counts the work items as left out and exits 1. Run it again later.

Unproven until the first live pass: the facts query (`issues` with `completedAt`, `state { type }`, `labels`, `relations` and
`inverseRelations`) against real Linear. Its page sizes (25 issues, 20 labels and 10 relations each way) are chosen to keep
its complexity far under Linear's cap of 10,000; a work item with more labels or relations than that fails the run. Also unproven:
the answer Linear gives a rate-limited key.

The workbench never reaches the tracker, so its card shows what the last run stored; an older database without the table
shows "No figures yet". The run reads the history of every work item that is not Cancelled, one request each: expect it
to take a while on a large team: one request for the history of each work item that is not Cancelled, and one for the
comments (every page) of each that is Done or was handed back, so up to twice as many requests as before the batches.

## Running the merge loop

`kiln-runtime merge once [--dry-run] --config <kiln.toml> [--root <repository>]` runs one pass of the merge loop (the
`factory-merge` skill's job, with the `integrate` agent's runbook as code, and no model): it reads every factory PR in
review, merges the approved ones as one batch (an integration PR, one merge commit, one deploy), and posts the records
and hand-backs to Linear. `kiln-runtime merge clear --config <kiln.toml> [--root <repository>]` closes an open stop.

- It is **live by default**. It refuses (exit 2) unless the configuration has `[merge] enabled = true`; a `[merge]`
  section with a bad key refuses too, naming each key. Both commands check this first, before the Linear token is used,
  the lock or the database. It stays off until the person turns it on for the first watched pass.
- **A person's approval only.** A PR is approved when a latest review of its current head is `APPROVED` by a person
  (`OWNER`, `MEMBER` or `COLLABORATOR`, not a bot, not the PR's author) and no reviewer's latest is
  `CHANGES_REQUESTED`. The product owner's acceptance does not approve a PR here: the report shows it as `accepted, waits
  for a person`. A review that cannot be read (a deleted account) holds that PR and blocks the dispatch.
- A batch is dispatched only once the deploy of the one before is recorded, as the skill says. A merged work item with a
  trusted `handed back (deploy)` record and no `deployFailed` label (a failure a person cleared) counts as acknowledged and
  does not hold the batch; while the label is on, it does, and so do an open stop, an incomplete read and a `main` whose newest
  Postsubmit run is not green; an integration PR left
  open by an earlier pass is resumed (or closed, when nothing in it is approved now) instead of a new batch. A batch whose CI is still running is not waited on: the pass ends with `waiting for CI on #<B>` (a status line,
  exit 0), and the next pass reads GitHub again and resumes it. A batch that was interrupted is resumed the same way.
  Kiln does either only to an integration PR its database records it opened. Any other is left alone, whoever opened it,
  and nothing is batched while it is open: the pass says so and exits 1 until a person merges or closes it. The same
  holds after the database is lost, and for a PR whose record was never written (the pass was cut off as it opened it).
- `--dry-run` does not need `[merge] enabled`, and may run from a linked worktree. It takes no lock, opens
  no database (so an open stop is not checked, and the report says so), writes nothing to Linear or GitHub and
  dispatches no batch. It still runs `git fetch` and the read-only `batch.py` subcommands, and still reads the Linear
  token file. It prints what a live pass would do.
- The served repository builds with Bazel. A batch's version commit changes `version.bzl` alone, and before the
  integration branch is pushed the pass runs, in the integration worktree, `just test-host --config=ci`, then
  `just test-wasm --config=ci` if the host's tests passed, then `just format-check`. The trial merge, the release level,
  the merge and the version are `<factory_dir>/scripts/batch.py`, run in the main checkout; the GitHub App's token is
  `<factory_dir>/scripts/app_token.py`.
- Only the implement loop prepares a pull request that is behind, red or in conflict: it rebases one that is behind (a
  conflict goes to a person), has its `merge` station fix failing checks and findings, and checks the result with the
  flow's own gate. The `merge` station's sandbox is not provisioned yet, and its runbook has it stop when it cannot run
  the tests, so such a fix is left to a person for now. With the implement loop off, merge hands such a pull request back
  to a person (the needs-review label and a comment) and leaves its state alone.
- A live pass must be run with `--root` set to the **main checkout**: a linked worktree is refused (exit 2), since the
  integration worktree is derived from it. Before a batch it checks the host: the GitHub App's key, `gh auth status` as
  the person, `just`, `npm` and `docker info`; one missing refuses with exit 2 before anything is pushed.
- `[merge]` in `kiln.toml` (see `deploy/kiln.example.toml`): `enabled` (default off), `integration_dir` (absolute path;
  default `<main checkout>/../worktrees/integration`), `test_timeout_minutes` (default 180) and `bisect_max_runs`
  (default 3; 0 is the off switch for the search below: a red batch is handed back whole, with no search and no stop, and a
  search left open is dropped). A key `[merge]` does not know is refused.
- **A red batch is bisected.** With a database, a batch that is red is not handed back whole. It is split in two by
  ascending PR number, and the halves are built one after the other as ordinary batches (each on the then-current `main`,
  after the previous deploy is recorded, and never past an open stop). A red half is split again; a green half is merged
  and the other is tried next; a head that moved, or an approval that went, drops that PR out of its half. A red batch of
  one is the culprit: it is handed back with the CI failure and **no stop**, and what is left of the search stays approved
  and goes in an ordinary batch. The whole search spends at most `bisect_max_runs` runs of CI (the red run that began it
  is not counted); out of runs with no culprit, everything still under suspicion is handed back and a stop is recorded
  (`kiln-runtime merge clear` closes it). The search is kept in the database's `merge_bisects` table (one per repository),
  and the integration PRs it closes are noted in `merge_bisected` so that the recovery of a lost red report leaves them
  alone. A search the database cannot give back is dropped, and a red batch is handed back whole, as without a database.
- A lock file `merge.lock` beside the database keeps two passes from running at once; a pass that finds it held prints
  `another pass is running` and exits 0. Each live pass records a row in the database's `merge_passes` table and prints
  a `merge:` status line: the last pass and its outcome, or the open stop as `stopped at <step>: <reason>`.
- **Stops.** A batch the runbook cannot go on with (a failed step, for example `main`'s last deploy still running)
  records a stop and reports `Stopped at`, `Why` and `State left`; the pass exits 1. While a stop is open every pass
  still reads and records, but dispatches nothing and exits 1 (`blocked by an open stop`). A person reads the state left,
  puts it right, and runs `kiln-runtime merge clear`, which closes the stop (`no open stop` when there is none). `merge clear`
  takes the same lock, and exits 1 without clearing when a pass holds it: run it again when the pass has ended.
- Exit codes (`merge once`): 0 the pass finished, another pass holds the lock, or a batch waits for CI; 1 an error, a
  stopped batch or an open stop; 2 refused (the owner, `[merge]`, the configuration, a linked worktree as `--root`, a
  missing host tool, usage); 130 stopped by Ctrl-C or SIGTERM. `merge clear`: 0, 1 (lock held), 2. What 130 promises: the running command
  (`just test-host`, a read) is stopped with its process group, and no push, `gh pr create` or `gh pr merge` starts after the signal; the run
  ends with the state left said (`stopped by signal, nothing merged`) and resumable, a PR left open waiting for the next
  pass. What it does not: a push, a `gh pr create` or a `gh pr merge` already running is let finish (it is not rolled
  back, and its result is read and reported as always), and a second signal ends Kiln at once.
- The pushes and the merge are the only effects that cannot be undone. The merge is made as the person (`gh` without the
  App token) with `--match-head-commit`, only while `origin/main` is still where the batch started. `gh` and `git` reads
  have no timeout of their own.

First live pass: run `--dry-run` against the real PRs, then set `[merge] enabled = true` and run one pass
with a single approved PR, watched. A failure there is a bug to fix, not a reason to merge by hand around it. Roll back by
setting `enabled = false` again, between passes, with no stop open (read its State left, put it right, run `kiln-runtime merge clear` first) and no batch mid-run: an open Kiln stop lives only in Kiln's database, and the skill cannot see it.

Schedule it with launchd (`deploy/kiln.merge.plist.example`, every 600 seconds) or cron, for example (`just`, `npm` and
`docker` must be on that `PATH`, and `gh` logged in as the person; no `GH_TOKEN` is set, since the merge is the
person's):

```
*/10 * * * * cd /path/to/cityloom && PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin /path/to/kiln-runtime merge once --config /path/to/kiln.toml --root /path/to/cityloom >> /path/to/kiln-merge.log 2>&1
```

Unproven until the first live pass: `batch.py` run by Kiln; `just db` (Docker) from a launchd or cron environment;
`npm ci`; the `gh` shapes of `pr checks --json`, `run list` and `api .../reviews`; `gh pr merge` as the person from a
process whose environment holds the App token; `<main checkout>/../worktrees/integration` as the shared worktree path
with a session that still uses it; under launchd, `gh` reaching its credential (keychain) from the agent's session. The integration-branch design has never been watched live on `main`, and Kiln
ports it faithfully (a bug in the runbook is ported with it); the **Resume** path for an open batch has never run live.
`Waiting` and Resume's re-proof recompute the batch on every pass, which costs minutes.

## The workbench

The daemon records where every issue is (the shadow pass, `shadow once`, in every paired repository) after a live run of any loop, at most every five minutes for each paired repository, up to 15 minutes (three repositories or more), so the stored line, and the workbench over it, follows what the loops do; a failed recording is logged and never fails the run, and a `--dry-run` daemon records nothing.

`kiln-workbench` is a read-only view of the stored line: overview (what was recently completed, what needs you and what is running), the pipeline of every product (its
issues under the phases Intake, Plan, Build, Merge and Deploy, then Handed back, Done and Other; each phase with its loop's
newest run, each card with its issue's), an issue (where it is among the phases, its loop runs, places, attempts and
deploy actions), a loop run (`#/run/<id>`: how it ended, and each task's gate checks, guard verdicts and runs in order),
an agent run's activity (below) and health. The pipeline shows all products at once, or one chosen with the filter
(`#/pipeline/<product>`). Old `#/line/...` links open the pipeline; one that names a project whose product is called otherwise says no product is called that, and offers all of them. It reads Kiln's database and writes nothing, not to the database, Linear, GitHub or git. It is the
`kiln-workbench` crate (the read-only API, the `kiln-workbench` command and the Leptos front end, compiled to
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

Configure: copy `deploy/kiln-workbench.example.toml` to a private path, for example `~/.config/kiln/kiln-workbench.toml`. Keys:
`db_path` (Kiln's database; a missing file reads as empty and is never created), `port`,
`static_dir` (the built `dist`; nothing outside it is served),
and optionally `hidden_token_file` and `stale_after_secs` (default 1800). The server listens on 127.0.0.1 only, on a port
other than the webhook listener's. There is no bind option, and a `bind` key is refused.

A screen calls itself stale when a repository it shows has not been recorded without read errors for
`stale_after_secs`: a repository whose passes keep failing, or that no pass has reached, makes it stale even while
others record. Health lists each repository with its last such recording and marks the stale ones. When upgrading, restart the daemon before
`kiln-workbench` (or run `shadow once`): until a pass has written the catalog, the workbench shows no projects and nothing waiting.

The repositories, products and projects come from the database, so there is nothing to list here. The daemon's recording
pass (and `shadow once`) writes them from `kiln.toml`: a product is a `[[products]]` entry, or without a `[workspace]`
the `team` of a project. A repository that leaves `[workspace]` leaves the workbench at the next recording. `/api/overview` counts
each product's issues in flight and PRs awaiting approval against the caps of its primary repository; no page shows
them. The old `repo`
and `[[projects]]` keys are ignored, and `kiln-workbench` says so when it starts.

Run:

```
cargo run -p kiln-workbench --release -- --config ~/.config/kiln/kiln-workbench.toml
```

or keep it running with launchd (`deploy/kiln.workbench.plist.example`; copy it to `~/Library/LaunchAgents/`, replace the
placeholders):

```
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/app.cityloom.kiln.workbench.plist
launchctl bootout gui/$(id -u)/app.cityloom.kiln.workbench
```

Then open `http://127.0.0.1:<port>/`.

#### Upgrading from `kiln-gui`

The command, its config file and its launchd job were called `kiln-gui`; the old names are not read. Do these in order,
so that the old service no longer holds the port:

1. Stop the old service: `launchctl bootout gui/$(id -u)/app.cityloom.kiln.gui`, then delete
   `~/Library/LaunchAgents/app.cityloom.kiln.gui.plist`. If you started it by hand instead, stop that process.
2. In the checkout, delete what is left of the old crates: `rm -rf crates/kiln-gui crates/kiln-gui-server crates/kiln-gui-bin`.
   Git leaves their untracked build output (`dist`) behind, and a folder under `crates/` without a `Cargo.toml` stops
   every cargo command.
3. Rename your `kiln-gui.toml` to `kiln-workbench.toml`.
4. In it, set `static_dir` to the checkout's `crates/kiln-workbench/dist`.
5. Build the front end (`./scripts/build-workbench.sh`) and the command (`cargo build --release -p kiln-workbench`).
6. Copy `deploy/kiln.workbench.plist.example` to `~/Library/LaunchAgents/app.cityloom.kiln.workbench.plist`, replace
   the placeholders, and `launchctl bootstrap` it as above.

To look at the workbench without a real store, write a fixture database and a matching config (it refuses to overwrite a file,
reads nothing real, and `--stale` makes the newest decision two hours old). It includes running work, a feed and a
withheld feed, whose leases last six hours:

```
cargo run -p kiln-workbench --example make_fixture --features test-support -- /path/fixture.db
kiln-workbench --config /path/kiln-workbench.fixture.toml
```

### Running and agent activity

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

#### Masking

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
- GET only, and the answers are text only.
- The details of hidden tests are behind a separate bearer token, kept in `hidden_token_file` (mode 0600, refused
  otherwise). Leave the key out to turn them off. The page holds the token in memory only, never in storage or a URL.
- Never tunnel or forward the port, and never log the token.

Health lists each repository's last recording without read errors. It reads the daemon's own records: when it started and each loop's last run and sweep, the wake-ups not yet done
(the queue), and when each webhook source was last heard. Until a daemon has started on the database those three show
as not recorded. Providers' limits are not stored yet and always show as not recorded. Judging runs and hidden-test
reports show as unavailable until a source is wired. Its last panel lists the ten newest intake, plan and merge passes together,
newest first, each with its counts (an intake pass from before the plan loop also says how many it planned).

The titles, states and pull requests of issues come from the store's new nullable columns. Rows written before those
columns existed show their keys only.

## Running the implement loop

`kiln-runtime implement once [--dry-run] [--max N] --config <kiln.toml> --root <repository>` runs one pass of the implement
loop for **all three flows** (docs, tests, which is off (above), and code; the `factory-implement` skill's job, with its stations'
runbooks as code): it places every planned issue, and moves each on by as many stations as it can, side by side, from the
worktree through the writer or test-writer, the gate, review, evidence and the PR to `linear.states.review`, posting the
skill's records in the skill's shapes. The model stations (`planner`, `test_writer`, `writer`, `reviewer`, `evidence_check`
and the `merge` station) run as `claude -p` in 2b's sandbox; their commits come back as a git bundle through the import
checks. The docs gate (`gate.py docs`, `just db`, Docusaurus, Playwright), pushes and PRs run on the host; branch code (the
code flow's red and green gates, evidence capture and product owner) runs only in
sandboxes (below). With `"implement": "kiln"` the skill skips all three flows.

### The code flow

For an issue whose triage record says `Flow: code`, one pass takes the issue as far as it can, in this order, and a later
pass goes on from the records, the branch and the PR it finds: the `test-writer` writes the failing tests as a **red
commit** (kept local to the worktree); the **red gate** (`gate.py red`, in a gate sandbox) must pass; the `implement`
station writes the code; the **green gate** (`gate.py green`, in a gate sandbox) must pass, and only then the branch is
pushed as the GitHub App; the `reviewer` reads it; the evidence of the running app is captured in an app sandbox
(`<factory_dir>/scripts/capture-app.sh`); the PR is opened or edited; the `merge` station brings it up to date and green (its
sandbox is not provisioned yet: see [the merge loop](#running-the-merge-loop)); the
product owner (`factory-accept`'s steps) judges the feature by using the running app and posts `accepted`, `rejected <k>`
or `deferred`; the issue moves to `linear.states.review`. A rejection runs a **rejection round** in the same pass (a
test-writer first when a finding needs a new test, then the implementer, green gate, review and evidence again) up to
`rounds.accept`; a third rejection is a deferral to a person. The records are in the skill's shapes, so the merge and
deploy loops read them unchanged.

- **Sandboxes.** Each gate job and each evidence capture gets its own container, `kiln-gate-<epoch>-<id>`, with a new
  database of its own on the shared Postgres (owned by its work item's role, not a superuser; dropped with the sandbox), provisioned by `crates/kiln-runtime/sandbox/provision.sh` (a fixed script a
  station cannot change) while the network allows only the hosts of the policy's `data.json` (`registries` there; `[implement.gate_sandbox] registries` only
  names what Kiln proves to be reachable, by its first host); the branch's dependencies
  are fetched (below), then the network is closed for good before anything of the branch runs, as a restricted uid. The sandbox
  holds no GitHub, Linear or provider credential; the branch is cloned in, and only the main checkout and the tiles are mounted, read-only. The host never runs branch
  code or the app for the code flow, and a test proves the host gate path is closed to it. The sandboxes are counted
  against `heavy_limit` (gates and the app capture; a station's model run is not a heavy step and runs alone under the pass
  lock). The product owner's app run is not one of these: it happens in the model station's sandbox (below).
  When a sandbox is removed, its database goes, and so do the test databases (`_sqlx_test_*`) its role owns that nothing is
  connected to: `#[sqlx::test]` names them after the test alone, so one left behind would fail that test for every other issue.
  Gates of two issues that run at the same time can still meet: while one holds such a database, the same test fails in the other.
- **The checked fetch.** Bazel runs programs while it fetches (patch scripts, repository rules), so while the network is
  open it never works in the branch's tree. The sandbox starts from the warm image of the commit of `origin/<base>` that the
  branch forked from. `check_fetch.py` (from `factory_dir`) writes `/work/fetch`: that commit, with the branch's crate
  specs and lock files checked and written anew. Kiln runs `bazel mod deps` there, verifies the tree, fetches, verifies it
  again and shuts Bazel down; only then does `npm ci --ignore-scripts` run on the branch's own files. All of this has 30
  minutes. A branch the checker refuses fails the gate with its `FAIL fetch:` line (a forgotten repin is one), and a station
  does not start on it: the implement loop hands such an issue to a person, with the line. Afterwards the network is closed,
  Bazel is told to download nothing (`common --nofetch`), and the gate and the product owner get the fetch's
  `MODULE.bazel.lock`. The test-writer and the implementer keep the branch's own lock, since their commits come back from
  their clone.
- **Provisioned stations.** The code flow's stations (`test_writer` red, `implement`, `product_owner`) run in the model
  sandbox with the gate or app role provisioned (offline inputs, a database). They reach the
  provider through the proxy with a placeholder key, so the key itself is not in the sandbox.
  **Crates:** a change to a third-party crate goes to a person: no station makes one, and how to automate it is not
  decided. The implementer alone still reaches `crate_hosts` in the policy's `data.json` (`index.crates.io` and
  `static.crates.io`, which only serve downloads), and Bazel alone is pointed at the proxy (by the station user's bazelrc),
  for downloading crates. **`just repin` cannot be run there:** the workspace has a git dependency, a repin runs `git fetch`
  on it, and GitHub is not one of those two hosts. The proxy checks only the host a connection asks for, not what is sent
  inside it, so this is one more
  way out of a sandbox that runs the model. The policy is read from `[sandbox] policy_dir`: it must be as new as the daemon,
  or the implementer's sandbox is refused.
  **Scan:** as a second barrier, before anything leaves the sandbox Kiln looks on the host for the API key's value in
  the exported commits, the answer and the product owner's files, and the run fails if it is there. It finds the value as it
  is, reversed, in hex (upper or lower case) and in base64 at any alignment. It cannot see a value that is split up,
  encrypted, encoded another way, or inside compressed data such as a picture or an archive. The run also fails if the
  key's file cannot be read. Branch code can still spend the provider's quota
  through the proxy, up to the policy's limits.
- **Start-up sweep.** A live pass first removes the stale `kiln-gate-*` sandboxes a crashed pass left (older than the longest
  job can run, or of an unreadable name; a younger one may be another pass's gate, still running). Only names with that
  prefix are touched; a failed listing or removal is logged and never aborts the pass. The model stations' sweep leaves
  these alone.
- **Switches.** All of these must hold for a live pass, else it refuses (exit 2): `[implement] enabled = true`, `[implement.sonar]` and `[implement.gate_sandbox]` (every key required;
  `deploy/kiln.example.toml`), and `[runner]`. A dry run needs none. The product owner's step
  reads `linear.intake`, `rounds.accept` and `allowed_authors` (a comment from anyone else is a machine's) from the
  configuration, and it sees comments only from `allowed_authors`.
- **`accepted` is advice.** Kiln's merge pass merges only on a person's approval at the head; an
  `accepted` record never merges anything. The `factory-merge` skill's merge loop does merge on it, in a person's place,
  and Kiln does not check that the skill is off: stop that loop before enabling this one. If acceptance-based merging is ever added, a `deferred` record must win over an `accepted` one there.

- It is **live by default**. It refuses (exit 2) unless the configuration has `[implement] enabled = true`, and
  `[implement.sonar]` and `[runner]` are set; a bad key refuses too, naming it. The refusals are checked first, before
  the Linear token is used, the lock or the database. It stays off until the person turns it on for the first watched pass.
- `--max N` limits how many issues a pass works on. `--dry-run` does not need `enabled`, may run from a linked
  worktree, takes no lock, opens no database, and runs no station, gate, build, push or write: it prints placement and the
  intended action per issue. It still reads Linear and GitHub.
- A live pass must be run with `--root` set to the **main checkout** (the worktrees are found from it, and the gates read
  CI's rules there; the gates and the factory scripts themselves are in `factory_dir`); a linked worktree is refused (exit 2). Before work it checks the host, in this order: the GitHub App's
  key yields a token, `gh auth status` succeeds as the person (without `GH_TOKEN`), `just`, `npm`, `npx` and `python3`
  answer `--version`, `docker info` succeeds (a running daemon), and `lsof` is on `PATH`; the first
  failure refuses with exit 2. The `tests` flow is off (above).
- `allowed_authors` must include **your own Linear user id** (and the Linear key's own user). The loop hands an issue back to
  a person by a comment and a label, and only a comment from a listed author counts: without your id, your `continue`
  after a hand-back is ignored and the issue stays handed back.
- `[implement]` (see `deploy/kiln.example.toml`): `enabled` (default off), `scratch_dir` (default
  `<main checkout>/../worktrees/implement-scratch`), `logs_dir` (default `<main checkout>/../worktrees/implement-logs`),
  `heavy_limit` (default 5), `gate_docs_timeout_min` (30), `gate_tests_timeout_min` (120), `pre_implement_timeout_min` (30) and `max_import_bytes` (5 MiB).
  **Pre-implement hooks.** The executables of `.kiln/hooks/pre-implement.d/` in the main checkout run, in the order of their
  names, in an issue's workspace before that issue's first step of a pass (once per issue per pass, not per step), so they
  can prepare what the gates need and the branch does not hold, such as the map tiles of `[implement.gate_sandbox] tiles_dir`
  (`just prepare montreal`). They are read from the main checkout, never from the workspace: the branch is written by
  stations and a hook runs on the host outside the sandbox, so only merged code may be one. A hook gets the host's
  allow-listed environment (`PATH`, `HOME`, `LANG`, `TMPDIR`, `CARGO_*`, `RUSTUP_*`, `NODE_*`; no token of any service) plus
  `KILN_ISSUE` and `KILN_MAIN_CHECKOUT`, and each may run `pre_implement_timeout_min` minutes. A file that is not
  executable, and a name that starts with a dot, is skipped. The first hook that exits non-zero, times out or cannot start
  stops the run: the issue is not worked this pass, and the pass reports the hook, its exit status and the end of its
  output as an error (exit 1). Nothing is written to the issue, and the next pass runs the hooks again, so a hook must be
  quick when there is nothing to do. A dry run runs none.
  **A hook must report its percent done.** Each line it prints (stdout or stderr) is written to Kiln's log as it comes,
  as `kiln: <issue>: <hook>: <line>`, so a hook that may take more than a moment prints how far it is, at least every 30
  seconds. Kiln does not check this. A program that buffers its output when it is not writing to a terminal must flush it.
  **`[implement.sonar]` is required while the loop is enabled** (`base_url`, `project_key`, optional `token_file`): the
  merge station reads SonarCloud for the PR's head, and without it a PR could be ready on CI alone, so the pass refuses.
  For a project whose Sonar no longer analyses pull requests, set `pull_requests = false` in that section (default true):
  the merge station and the merge loop then neither require the `SonarCloud analysis` check nor read findings for a PR's
  head. A Sonar check that is still listed and fails stops them as any failing check does.
  The loop also reads `rounds.*`, `github.base`, `github.evidenceBranch`, `linear.team` and `linear.states.*` from
  the factory's `config.json`.
- **Per-station runner overrides**: `[runner.stations.<station>]` with `model`, `memory` and `timeout_seconds`, for
  `triage`, `planner`, `test_writer`, `implement`, `writer`, `reviewer`, `capture`, `evidence_check`, `merge`,
  `product_owner` and `walkthrough`. A station without one gets the shared `[runner]` values; the merge station is meant for Opus.
- **`[notify]`**: who is told when a work item waits in `Plan Review`, `In Review` or `Handed Back` (see `deploy/kiln.example.toml`
  and "The delivery line").
- **`Waiting`**: an issue that needs nothing from a person but is not ready (a gate or build still running, CI pending, the
  PR not yet `CLEAN`, the heavy-step limit reached, the pass interrupted) is reported `waiting: <why>` and left for the next
  pass, which reads Linear, GitHub and the store again; nothing is written for it. A gate runs as a detached host
  process that a later pass polls and collects.
- One pass at a time: `implement.lock` beside the database; a pass that finds it held prints `another pass is running` and
  exits 0. Each live pass records a row in the database and prints an `Implement:` line (`N advanced, N handed back, N
  waiting`).
- A station run that fails is an error of the pass, and the next pass runs it again. A run in which Claude worked and nothing usable
  came out (a timeout, commits that were refused or could not be read) is counted: the third in a row hands the issue back; an answer
  ends the row, and so does a person's "continue". A sandbox that cannot be made or lacks a tool, an API key file
  that cannot be read and Claude's own errors are not counted, as every issue meets them. The planner's revision of the faults is bounded by `rounds.green` instead, and the product owner and the merge
  station hand back on their first failed run.
- When the import refuses a station's commits for what they change, their bundle is kept, owner-only, in
  `<[implement] scratch_dir>/import/refused/`, named for the issue when the station gives its key (the test-writer does),
  and the pass prints the path. The newest 20 stay. Read one with `git fetch <file> HEAD:refs/refused` in the issue's
  worktree, then `git diff HEAD...refs/refused`, and delete the ref afterwards. Do not run anything from it.
- Exit codes (`implement once`): 0 the pass finished (waiting issues included) or another pass holds the lock; 1 an error,
  or a stop (a refused API key, a limit or an interrupt in a station, a failed write); 2 refused (the owner, `[implement]`,
  `[implement.sonar]`, `[runner]`, the configuration, a linked worktree as `--root`, a missing host tool, usage); 130
  stopped by Ctrl-C or SIGTERM, between issues or before the next irreversible step.
- A pass killed at any step is resumable: every end state is a record, a PR, a branch or a store row the next pass
  recognises, and a repeat pushes, opens, comments and labels nothing twice. The pushes, `gh pr create|edit` and the
  evidence-branch push are the only effects that cannot be undone, each preceded by a fresh read.
- The gate's child environment is an allow-list (`PATH`, `HOME`, `LANG`, `E2E_PORT`, `DATABASE_URL`, `NODE_*`, `CARGO_*`,
  `RUSTUP_*`, `TMPDIR`): no Linear key, no App token, no `GH_TOKEN`. The docs gate is the one gate left on the host (it runs no
  branch code); the tests gate, with its `build.rs`, proc macros and tests, runs in a gate sandbox.

First live pass: run `--dry-run` against the real issues, then (with the merge loop already Kiln's) set `[implement] enabled = true` and run
`kiln-runtime implement once --max 1`, watched, from the main checkout. A failure there is a bug to fix, not a reason to build
by hand around it. Roll back by setting `[implement] enabled = false`, between passes, before `[merge]` (the merge loop stays Kiln's while any
Kiln-judged PR is open).

Schedule it with launchd (`deploy/kiln.implement.plist.example`, every 600 seconds) or cron, for example (`just`, `npm`,
`npx`, `docker`, `python3` and `lsof` must be on that `PATH`, and `gh` logged in as the person):

```
*/10 * * * * cd /path/to/cityloom && PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin /path/to/kiln-runtime implement once --config /path/to/kiln.toml --root /path/to/cityloom >> /path/to/kiln-implement.log 2>&1
```

**Unproven until the first live pass.** The real adapters were only tested through fakes. In particular: the bundle
import from a real sandbox; a writing station under the guard
inside the sandbox; `gate.py docs` run from a launchd or cron environment (database, Node, Chromium); Docusaurus serve and
Playwright screenshots under Kiln; the App-token push from a credential helper;
PR-body parity with the skill's; five issues at once with the heavy-step limit; killing a pass mid-gate; and `gh`
reaching its credential (keychain) under launchd.

**Unproven until the first live code-flow pass.** Everything above, plus, from the design: Postgres, Bazel, Playwright and
Chromium inside a sandbox with no network after the fetch step; the non-superuser database role; `gate.py
red|green` from inside a sandbox (paths); the product owner driving the app in its sandbox;
screenshots coming out as data; two or more gate sandboxes in parallel under the heavy-step limit; killing a pass mid-gate
leaving no sandbox or database behind. And these known gaps:

- `<factory_dir>/scripts/capture-app.sh` has never run.
- The capture is a cold initial load. A page that needs a project (map, street, intersection) may be the redirect page
  `index.html?missing=1`; the named spec or a seeded project is not exercised.
- Sandbox commands only exercised by scripted fakes: `mkdir -m 0700` and `chown`, the output format of `find`, `/usr/bin/node` and the Playwright browsers for the restricted uid, the app and
  Postgres on the port, and `provision.sh` itself.
- The product owner sees comments only from `allowed_authors`.
- After a rebase the START hand-back of a rejection round may mis-place the newest green commit; a `git cherry` fallback is
  a follow-up before the first live batch. Carried `Fixes rejection:` lines dropped after a rebase are cosmetic.
- The PR's checks are not re-read after the product owner has judged (skill step 9): only the step-0 checks cover them.
- The red-commit finding detection over-refuses (it matches the words "red commit" in any spelling, and so
  "required commit" and the like: a hand-back to a person); homoglyphs are an uncovered residual.
- `just setup` runs once at worktree creation, on the host, from `origin/<base>`'s justfile.
- The conflict-resolution review for rewritten red commits (`resolve`) is not covered by the code-flow reviewer block: a
  conflict beyond the version line stays a hand-back.
- The keyword heuristic that decides a rejection "needs a new test" can misjudge a finding.
- `.claude/agents/product-owner.md`, "The environment", still describes the host (`just db`/Docker, `just serve`, `lsof`); in the
  sandbox `DATABASE_URL` is given and there is no Docker, so the product owner may return `cannot-judge` until that section
  is adapted (a follow-up: the file is shared with the skill flow and was not changed here). The first live pass may hand
  back or defer every code issue until the provisioning (`provision.sh`: `just`, `git`, `python3` 3.11 or newer, `lsof`,
  Chromium, the root and `tests/e2e` `npm ci`) is verified live.
- `capture-app.sh` is only read, not run: it needs the root `node_modules` that the fetch's root `npm ci` now installs, and
  a static read cannot show it finds everything else.
- Heavy steps: the model stations (test-writer, implementer, reviewer, product owner) and their builds are not counted
  against `heavy_limit`; only the gate sandboxes and the app capture are, so a station can run beside five heavy steps.

## Running the daemon and the webhooks

`kiln-runtime daemon --config <kiln.toml> --root <main checkout>` is one long-running process, run by one launchd job
(`deploy/kiln.daemon.plist.example`). It holds a queue of wake-ups, a sweep that runs every loop on a timer (`[daemon]
sweep_secs`, default 600) and, when `[hooks]` is set, a webhook receiver on `127.0.0.1` that turns GitHub and Linear events
into wake-ups for the loops. It runs the same passes `kiln <loop> once` runs, and only the loops `kiln.toml`
enables (`--dry-run` runs all four, each dry, enabled or not). Without `[hooks]`, or while the tunnel is down, the
sweep alone still moves work. The `once` commands and the per-loop plists keep working; a loop must run from one of them or
from the daemon, never both. Only `/hooks/github` and `/hooks/linear` answer, each checked against its secret's signature.

### Set-up, in order

You run every step; `kiln-runtime daemon check` sends nothing.

1. **Tunnel.** Create a Cloudflare named tunnel and a DNS hostname for it (`cloudflared tunnel create <name>`,
   `cloudflared tunnel route dns <name> <public hostname>`). Copy `deploy/cloudflared.example.yml` to the tunnel's config, fill in
   the tunnel id, credentials file and hostname, and run `cloudflared tunnel run <name>`. Its own launchd job is yours to set up.
2. **Two secrets.** Make one random secret per source, each in its own file with mode 0600, never pasted into a chat, an
   issue, a log or a command line:
   `openssl rand -hex 32 > /path/to/github-webhook-secret && chmod 600 /path/to/github-webhook-secret` (the same for the
   Linear file; `umask 077` first avoids a window with a wider mode). In `kiln.toml` add `[hooks]` with `public_host` (the
   hostname from step 1), `code_host_secret_file`, `tracker_secret_file` and `tracker_org`; `deploy/kiln.example.toml` lists every key
   and its default.
3. **Register the webhooks.**
   - GitHub: the factory GitHub App's webhook. URL `https://<public hostname>/hooks/github`, the GitHub secret, events:
     pull request, pull request review, pull request review comment, check suite, workflow run, push.
   - Linear: a webhook for the team Cityloom. URL `https://<public hostname>/hooks/linear`, the Linear secret, resources:
     issues and comments.
4. **Check.** `kiln-runtime daemon check --config <kiln.toml> --root <main checkout>`. It sends nothing. It reads the
   `[daemon]` and `[hooks]` settings, the two secret files (there, mode 0600, not empty), whether `127.0.0.1:<port>` can be
   bound (it binds and drops it), which loops the daemon would run and which it would not, and whether another
   process holds a loop's lock. It then lists the steps still yours. Exit 0 when every local check passed, 1 when one failed, 2 when the config cannot be loaded.
5. **Dry run.** `kiln-runtime daemon --dry-run --config <kiln.toml> --root <main checkout>` and watch its output. All four
   loops run in their own dry-run mode, enabled or not, so nothing is written to Linear, GitHub or git. Trigger a few
   events (comment on an issue, push a branch) and read the `hook ...` lines. Stop it with Ctrl-C or SIGTERM.
6. **Capture, once.** Set `capture = true` in `[hooks]` and restart the dry run. The receiver keeps the latest verified body of
   each source and event type in `hook-capture/`, beside the database file (`<source>-<event>.json`, mode 0600). Compare
   them with `crates/kiln-runtime/tests/fixtures/hooks/`. If a real payload has a different shape from its fixture, the event map must change
   first: do not enable any loop until then. Then set `capture` back to `false`.
7. **The switch.** One loop at a time, in this order for each: (a) unload that loop's old launchd job
   (`launchctl bootout gui/$(id -u)/app.cityloom.kiln.<loop>`) and confirm its process has exited (for example
   `pgrep -f 'kiln .* once'` shows none, or its log is quiet); (b) set `enabled = true` in its section of `kiln.toml` (merge
   first, then implement); (c) load the daemon job (`launchctl bootstrap gui/$(id -u)
   <file>`). If the daemon is already running, restart it with `launchctl kickstart -k gui/$(id -u)/app.cityloom.kiln.daemon`
   (or `bootout` then `bootstrap`): a stop lets a running pass finish for `grace_secs` (60; the plist's `ExitTimeOut` (120) must stay above `grace_secs` plus a clean-up margin, or launchd kills the daemon first and orphans sandboxes), and a loop that was not enabled
   is picked up only after that restart. Never leave both running for the same loop.

### Watching it

`kiln-runtime daemon status --config <kiln.toml> [--root <repository>]` reads the daemon's database and works with the daemon
stopped. It shows when the daemon last started (pid, version), and per loop the last run and its outcome, the last sweep, the
number of unfinished wake-ups, any run of timeouts or panics and a back-off still running, and per webhook source the last
delivery, whether it is silent as of the last sweep and when it was last warned about. Exit 1 only when the database cannot
be read.

The log (`kiln-daemon.log` in the plist) holds lines that start `kiln-runtime daemon:`:

- `hook <source> <event> <id> -> <outcome>`: one delivery and what became of it (queued, nothing to queue, or why it was refused).
  No secret, address or payload is logged.
- `the <loop> loop is not run: <reason>` (at start-up): it is not enabled, or its settings are incomplete, in `kiln.toml`.
- `the <loop> loop was refused: ...`: the pass itself refused to run (the same refusals as `once`).
- `warning: no GitHub webhook delivery for N min although sweeps found changes; check the webhook and the tunnel`: see below.
- `info: no Linear webhook delivery ...`: the same for Linear, information only.
- `panic in thread ...`, `loop <loop> exceeded its deadline; exiting`: see below.

**Silent source.** A source is silent when it has delivered nothing for `[hooks] silent_secs` (default 1800) while a sweep
found changes (a run that acted). A source not heard since the daemon started counts from the start. It is logged once per
window, and the time survives a restart. GitHub's is a `warning`. Linear's is only an `info`, because whether Linear sends
events for the factory identity's own changes is not confirmed.

**Kill, sleep, hang.** A killed daemon restarts through KeepAlive (10 s apart), starts a pass again from the records, and
repeats no write. A pass that panics is recorded and the other loops and the receiver keep going; the loop is backed off
(60 s, doubling to 10 minutes, back to nothing after a success) and the sweep brings its work back. A pass past its deadline
(`deadline_<loop>_secs`) makes the daemon exit 70, and launchd restarts it; the timeout is recorded and counts toward the
loop's back-off. After a sleep the daemon notices the clock jump and runs a sweep. SIGTERM lets a running pass finish for
`grace_secs` (default 60), then interrupts it.

**Journal mode (a deliberate deviation).** The design asked for SQLite's WAL journal. The store keeps the default rollback
journal instead, with short `IMMEDIATE` transactions and a 10 s `busy_timeout`, because `kiln-runtime daemon status`
(`Store::open_read_only`) and the phase 4 workbench's read-only reader must work without depending on `-wal` and `-shm` files
(a read-only open of a WAL database needs them, and cannot create them).

**Config.** `[daemon]` (sweep, merge window and cap, grace, lock retry, per-loop deadlines) and `[hooks]` (port, public host,
two secret files, Linear organisation, default branch, silent window, capture) are in `deploy/kiln.example.toml`, every key with
its default. A bad key stops the daemon from starting. A missing, empty or group- or world-readable secret file stops the
receiver only; the loops keep running on the sweep.

### Unproven

- Real payload shapes (the fixtures come from the published schemas, not from deliveries).
- Linear delivery for the factory identity's own changes.
- Wake-from-sleep behaviour.
- Tunnel behaviour across sleep.
- Everything not watched live.
