# Treadle

Treadle is the software factory's coordinator, written in Rust. It is a Cargo workspace of its own, outside CityLoom's
product workspace and version; CI checks it in the `Treadle` job when a path under this folder changes.

- `treadle-core`: the library, including the placement function (the factory README's "Where an issue is").
- `treadle`: the command, `treadle`.

Phase 1 is shadow mode only. Treadle reads what the factory reads and says where it thinks every issue is, so that its
answers can be compared with `/factory`. It runs none of the factory's loops and changes nothing outside its own
database. The factory itself is unchanged: its skills still run the line. The design is a local document kept by the
owner; it is not in the repository.

## Build and test

Run these in `.claude/factory/coordinator/`:

```
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

Note: on a Mac whose default rustup host is x86_64, prefix them with `RUSTUP_TOOLCHAIN=stable-aarch64-apple-darwin`.

## Set up

1. Copy `treadle.example.toml` to a private path outside the repository, for example `~/.config/treadle/treadle.toml`.
2. Create a read-only Linear API key and save it in a file with mode 0600 (`chmod 600`); set `linear_token_file` to that
   file. Never paste the key into a chat, an issue, a commit or a command line. Treadle refuses a token file whose mode is
   not 0600.
3. Set `allowed_authors` (the Linear user ids whose comments count as a person's; at least one. Find yours by sending
   `{ viewer { id } }` to the Linear API with your read-only key, never pasting the key anywhere), `db_path`, and one `[[projects]]` entry
   per Linear project with its `linear_project_id`, `team` (the Linear team's name) and `paused`. The factory's own settings stay in
   `.claude/factory/config.json`, which Treadle reads too.
4. Give `gh` a GitHub token for this run: `export GH_TOKEN=$(python3 .claude/factory/factory.py token)` (run from the
   repository root; the token lasts about an hour).

## Run

Both commands take `--config <treadle.toml>` (required) and `--root <repository>` (the repository root holding
`.claude/factory/config.json`; default `.`, the current folder). Run them from the repository root, or pass `--root`.

```
cargo run --release --manifest-path .claude/factory/coordinator/Cargo.toml -p treadle -- shadow once --config ~/.config/treadle/treadle.toml
```

`shadow once` reads Linear (once per configured team, so issues in other projects or in none are seen), GitHub (through
`gh api`) and each issue's git worktree. It places every issue in the intake, fallback, working and review states, and
every issue in the done state updated in the last 7 days (it may be waiting for its deploy). It prints a status table
shaped like the factory's `Factory status`: a header (headed `Treadle shadow`), the `In flight` and `PRs open` counts,
then one row per issue with its `Loop` and `Where`. Below the table it may list issues that are in no configured project
(the person places them), each project or team that could not be read, and each issue that could not be read
(`<issue>: <why>`; that issue has no row, the others do). It exits 1 when any project, team or issue could not be read,
otherwise 0.

`shadow compare <status.md>` does the same pass and compares each issue's loop with a saved `Factory status` table. To
save one, run `/factory` and copy its `Factory status` output (the header, the counts and the table) into a file, for
example `status.md`; compare reads the table's `Issue` and `Loop` columns. Then:

```
... -- shadow compare status.md --config ~/.config/treadle/treadle.toml
```

## What it writes

Only its own SQLite file, at `db_path` (its folder is created if missing). Each pass records the decisions there; nothing
reads them back to place an issue, so deleting the file changes no placement. Shadow mode writes nothing to Linear,
GitHub or git. The Linear key is read-only.

## Running the triage station

`treadle station run triage <ISSUE> --config <treadle.toml> [--root <repository>]` runs the triage station on one Linear
issue; `treadle triage compare --config <treadle.toml> [--limit N] [--root <repository>]` runs it on the most recent N
(default 10) issues that carry one of the factory's three feasibility labels and prints, per issue, Treadle's verdict
next to the session's label and `agree` or `DISAGREE` (`AMBIGUOUS-LABELS` for an issue with two of the labels, which is
skipped; `FAILED` for a run that failed). The labels are read from `.claude/factory/config.json`, and the session's
verdict (its labels and its `**Factory · ...**` comments) is never shown to the station. That hides every
`**Factory · ` comment, including a handed-back question that a person's reply answers, so some `DISAGREE` lines may be
artefacts of the hidden context.

- Both need the `[runner]` section of `treadle.toml` (every key, including `source_remote`, the git remote of the
  coordinator's disposable clone at `source_repo`), `sbx`, and the person's Claude sign-in. Each run first refreshes
  that clone, runs the sandbox self-check (a failed check exits 2 before any station sandbox is made) and removes stale
  `treadle-` sandboxes.
- Exit codes: 0 the verdict was printed (for `compare`, every run finished), 1 a run failed, 2 refused (configuration,
  an issue that cannot be read from Linear, a failed source refresh, a failed self-check, usage), 130 stopped by Ctrl-C or
  SIGTERM (the running station is stopped and its sandbox removed first). `source_remote` may not carry a user name or
  password (`https://user:token@...` is refused). The verdict and the attempt id go to stdout; progress and reasons to stderr, never the prompt.
- The runner is read-only: it writes nothing to Linear or GitHub (the Linear key is only used to read), and only a row
  per run to Treadle's own database. Stations that write are plan 2c. The old `/factory-triage` skill stays the owner of
  triage.

## Reading the output

`shadow compare` prints, in this order:

- `Project <name> could not be read: <why>` for each project it could not read;
- `Issues in both: N`;
- `<issue>: Treadle says <loop>, the factory says <loop>` for each loop disagreement;
- `Only in Treadle: ...` and `Only in the factory's table: ...`, which are informational (the factory's table also lists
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

## Running the intake loop

`treadle intake once [--max <N>] [--dry-run] --config <treadle.toml> [--root <repository>]` runs one pass of the intake
loop (the `factory-intake` skill's job): it takes the issues the queue returns, runs the triage and planner stations on
them in sandboxes, checks each plan and posts the `**Factory · ...**` records, labels and state moves to Linear.

- It is **live by default**. It refuses (exit 2) unless `.claude/factory/owners.json` says `"intake": "treadle"` and the
  configuration has `[intake] enabled = true`. This differs from `deploy once`'s `--apply` on purpose: the owner switch
  is the guard. `owners.json` stays `"intake": "skill"` until the person switches it after the first watched pass.
- `--max N` takes at most N new issues in the pass, every issue taken counting, handed back or not (issues a stopped pass left between triage and plan are planned first and do not count).
- `--dry-run` needs neither the owner nor `[intake] enabled`. It writes nothing (no Linear write, no database row), takes
  no lock and runs no station; it prints what a pass would do.
- `[intake]` in `treadle.toml` (see `treadle.example.toml`): `enabled` (default off) and `tools_dir`, the absolute path of
  the directory of intake tools that the plan's faults check uses; the command refuses to start until it is valid. The
  live pass also needs the `[runner]` section, `sbx` and the person's Claude sign-in, as the station commands do.
- A lock file `intake.lock` beside the database keeps two passes from running at once; a pass that finds it held prints
  `another pass is running` and exits 0. Each live pass records a row in the database's `intake_passes` table.
- Exit codes: 0 the pass finished (or another pass holds the lock), 1 an error stopped part of the pass (the report is
  printed first), 2 refused (the owner, `[intake]`, the configuration, the allowed writer, the sandbox self-check, a failed
  source refresh, usage), 130 stopped by Ctrl-C or SIGTERM (the running station is stopped and its sandbox removed).
- A station failure writes nothing to Linear for that issue.

Before switching the owner to `"treadle"`, check that no issue sits between triage and plan (a `**Factory · triage:
feasible**` record written by the skill, with no `**Factory · plan**` yet): Treadle reads the record's three sections,
and one the skill wrote at that stage fails "the feasible record cannot be read" on every pass. It fails closed (nothing
is written for that issue), but the pass exits 1 each time until a person plans the issue or removes the record. Let the
skill finish those issues first.

A pass that finds Claude signed out or its usage limit reached stops at that issue (nothing is written for it, the
rest of the pass is skipped) and exits 1; its row says `Claude login failed` or `Claude limit reached`.

First live pass: run `--dry-run`, then set the owner and `[intake] enabled = true` and run `--max 1`, watched. A failure
there is a bug to fix, not a reason to post. Roll back by setting `"intake": "skill"` again; change the owner between
passes.

Schedule it with launchd (`treadle.intake.plist.example`, every 1800 seconds) or cron, for example:

```
*/30 * * * * cd /path/to/cityloom && GH_TOKEN=$(python3 .claude/factory/factory.py token) PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin /path/to/treadle intake once --config /path/to/treadle.toml --root /path/to/cityloom >> /path/to/treadle-intake.log 2>&1
```

Unproven until the first live pass (2b's live acceptance was skipped, and this is the first phase to run a model for
real): the `pkill` pattern on the `timeout ... claude` command line; Ctrl-C removing the sandbox; `timeout` in the
sandbox image; `claude --json-schema` accepting the triage schema and the planner's output shape; deny-glob and
compound-command behaviour; the Linear GraphQL fields for children and inverse relations; `sbx exec` passing argv
intact; `sbx create --clone` cloning HEAD; `selfcheck.sh`; `sbx cp` moving a file in and out of a sandbox
(`Sandbox::put_file` and `get_file`; the fake-runner tests pass, and `TREADLE_LIVE_SANDBOX=<name> cargo test sbx_file_round_trip_live
-- --ignored` is the live check, not yet run; the `sbx cp` stderr wording that makes a missing file `NotFound` is unproven until then). The planner may also be denied `cargo mutants` in the tests
flow, in which case that run fails and writes nothing.

## Running the merge loop

`treadle merge once [--dry-run] --config <treadle.toml> [--root <repository>]` runs one pass of the merge loop (the
`factory-merge` skill's job, with the `integrate` agent's runbook as code, and no model): it reads every factory PR in
review, merges the approved ones as one batch (an integration PR, one merge commit, one deploy), and posts the records
and hand-backs to Linear. `treadle merge clear --config <treadle.toml> [--root <repository>]` closes an open stop.

- It is **live by default**. It refuses (exit 2) unless `.claude/factory/owners.json` says `"merge": "treadle"` and the
  configuration has `[merge] enabled = true`; a `[merge]` section with a bad key refuses too, naming each key. Both
  commands check this first, before the token, the lock or any file. `owners.json` stays `"merge": "skill"` until the
  person switches it after the first watched pass.
- **A person's approval only.** A PR is approved when a latest review of its current head is `APPROVED` by a person
  (`OWNER`, `MEMBER` or `COLLABORATOR`, not a bot, not the PR's author) and no reviewer's latest is
  `CHANGES_REQUESTED`. The product owner's acceptance does not approve a PR here: the report shows it as `accepted, waits
  for a person`. A review that cannot be read (a deleted account) holds that PR and blocks the dispatch.
- A batch is dispatched only once the deploy of the one before is recorded, as the skill says; an integration PR left
  open by an earlier pass is resumed (or closed, when nothing in it is approved now) instead of a new batch. A batch whose CI is still running is not waited on: the pass ends with `waiting for CI on #<B>` (a status line,
  exit 0), and the next pass reads GitHub again and resumes it. A batch that was interrupted is resumed the same way.
- `--dry-run` needs neither the owner nor `[merge] enabled`, and may run from a linked worktree. It takes no lock, opens
  no database (so an open stop is not checked, and the report says so), writes nothing to Linear or GitHub and
  dispatches no batch. It still runs `git fetch` and the read-only `batch.py` subcommands, and still reads the Linear
  token file. It prints what a live pass would do.
- A live pass must be run with `--root` set to the **main checkout**: a linked worktree is refused (exit 2), since the
  integration worktree is derived from it. Before a batch it checks the host: the GitHub App's key, `gh auth status` as
  the person, `just`, `npm` and `docker info`; one missing refuses with exit 2 before anything is pushed.
- `[merge]` in `treadle.toml` (see `treadle.example.toml`): `enabled` (default off), `integration_dir` (absolute path;
  default `<main checkout>/../worktrees/integration`) and `test_timeout_minutes` (default 180).
- A lock file `merge.lock` beside the database keeps two passes from running at once; a pass that finds it held prints
  `another pass is running` and exits 0. Each live pass records a row in the database's `merge_passes` table and prints
  a `merge:` status line: the last pass and its outcome, or the open stop as `stopped at <step>: <reason>`.
- **Stops.** A batch the runbook cannot go on with (a failed step, for example `main`'s last deploy still running)
  records a stop and reports `Stopped at`, `Why` and `State left`; the pass exits 1. While a stop is open every pass
  still reads and records, but dispatches nothing and exits 1 (`blocked by an open stop`). A person reads the state left,
  puts it right, and runs `treadle merge clear`, which closes the stop (`no open stop` when there is none). `merge clear`
  takes the same lock, and exits 1 without clearing when a pass holds it: run it again when the pass has ended.
- Exit codes (`merge once`): 0 the pass finished, another pass holds the lock, or a batch waits for CI; 1 an error, a
  stopped batch or an open stop; 2 refused (the owner, `[merge]`, the configuration, a linked worktree as `--root`, a
  missing host tool, usage); 130 stopped by Ctrl-C or SIGTERM. `merge clear`: 0, 1 (lock held), 2. What 130 promises: the running command
  (`just test`, a read) is stopped with its process group, and no push, `gh pr create` or `gh pr merge` starts after the signal; the run
  ends with the state left said (`stopped by signal, nothing merged`) and resumable, a PR left open waiting for the next
  pass. What it does not: a push, a `gh pr create` or a `gh pr merge` already running is let finish (it is not rolled
  back, and its result is read and reported as always), and a second signal ends Treadle at once.
- The pushes and the merge are the only effects that cannot be undone. The merge is made as the person (`gh` without the
  App token) with `--match-head-commit`, only while `origin/main` is still where the batch started. `gh` and `git` reads
  have no timeout of their own.

First live pass: run `--dry-run` against the real PRs, then set the owner and `[merge] enabled = true` and run one pass
with a single approved PR, watched. A failure there is a bug to fix, not a reason to merge by hand around it. Roll back by
setting `"merge": "skill"` again; set the owner to `skill` between passes, with no stop open (read its State left, put it right, run `treadle merge clear` first) and no batch mid-run: an open Treadle stop lives only in Treadle's database, and the skill cannot see it.

Schedule it with launchd (`treadle.merge.plist.example`, every 600 seconds) or cron, for example (`just`, `npm` and
`docker` must be on that `PATH`, and `gh` logged in as the person; no `GH_TOKEN` is set, since the merge is the
person's):

```
*/10 * * * * cd /path/to/cityloom && PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin /path/to/treadle merge once --config /path/to/treadle.toml --root /path/to/cityloom >> /path/to/treadle-merge.log 2>&1
```

Unproven until the first live pass: `batch.py` run by Treadle; `just db` (Docker) from a launchd or cron environment;
`npm ci`; the `gh` shapes of `pr checks --json`, `run list` and `api .../reviews`; `gh pr merge` as the person from a
process whose environment holds the App token; `<main checkout>/../worktrees/integration` as the shared worktree path
with a session that still uses it; under launchd, `gh` reaching its credential (keychain) from the agent's session. The integration-branch design has never been watched live on `main`, and Treadle
ports it faithfully (a bug in the runbook is ported with it); the **Resume** path for an open batch has never run live.
`Waiting` and Resume's re-proof recompute the batch on every pass, which costs minutes.

## Running the implement loop

`treadle implement once [--dry-run] [--max N] --config <treadle.toml> --root <repository>` runs one pass of the implement
loop for the **docs and tests flows** (the `factory-implement` skill's job for those two flows, with its stations'
runbooks as code): it places every planned issue, and moves each on by as many stations as it can, side by side, from the
worktree through the writer or test-writer, the gate, review, evidence and the PR to `linear.states.review`, posting the
skill's records in the skill's shapes. The model stations (`planner`, `test_writer`, `writer`, `reviewer`, `evidence_check`
and the `merge` station) run as `claude -p` in 2b's sandbox; their commits come back as a git bundle through the import
checks. Gates (`gate.py docs|tests`, `just db`, Docusaurus, Playwright, `cargo-mutants`), builds, pushes and PRs run on the
host. The **code flow stays the skill's**: Treadle leaves those issues alone, and `factory-implement` skips only the two
flows Treadle owns.

- It is **live by default**. It refuses (exit 2) unless `.claude/factory/owners.json` says `"implement": "treadle"`, the
  configuration has `[implement] enabled = true`, and `[implement.sonar]` and `[runner]` are set; a bad key refuses too,
  naming it. The refusals are checked first, before the token, the lock or any file. `owners.json` stays
  `"implement": "skill"` until the person switches it after the first watched pass.
- `--max N` limits how many issues a pass works on. `--dry-run` needs neither the owner nor `enabled`, may run from a linked
  worktree, takes no lock, opens no database, and runs no station, gate, build, push or write: it prints placement and the
  intended action per issue. It still reads Linear and GitHub.
- A live pass must be run with `--root` set to the **main checkout** (the worktrees, the gates and the factory scripts are
  found from it); a linked worktree is refused (exit 2). Before work it checks the host, in this order: the GitHub App's
  key yields a token, `gh auth status` succeeds as the person (without `GH_TOKEN`), `just`, `npm`, `npx` and `python3`
  answer `--version`, `docker info` succeeds (a running daemon), `lsof` is on `PATH`, and the file
  `<tools_dir>/bin/cargo-mutants` exists (`PATH` does not satisfy this one); the first failure refuses with exit 2.
- `allowed_authors` must include **your own Linear user id** (and the Linear key's own user). The loop hands an issue back to
  a person by a comment and a label, and only a comment from a listed author counts: without your id, your `continue`
  after a hand-back is ignored and the issue stays handed back.
- `[implement]` (see `treadle.example.toml`): `enabled` (default off), `scratch_dir` (default
  `<main checkout>/../worktrees/implement-scratch`), `logs_dir` (default `<main checkout>/../worktrees/implement-logs`),
  `tools_dir` (the `.tools` directory whose `bin/` holds `cargo-mutants`; default `<main checkout>/.tools`), `heavy_limit`
  (default 5), `gate_docs_timeout_min` (30), `gate_tests_timeout_min` (120) and `max_import_bytes` (5 MiB).
  **`[implement.sonar]` is required while the loop is enabled** (`base_url`, `project_key`, optional `token_file`): the
  merge station reads SonarCloud for the PR's head, and without it a PR could be ready on CI alone, so the pass refuses.
  The loop also reads `rounds.*`, `github.base`, `github.evidenceBranch`, `linear.team` and `linear.states.*` from
  `.claude/factory/config.json`.
- **Per-station runner overrides**: `[runner.stations.<station>]` with `model`, `memory` and `timeout_seconds`, for
  `triage`, `planner`, `test_writer`, `implement`, `writer`, `reviewer`, `capture`, `evidence_check`, `merge` and
  `product_owner`. A station without one gets the shared `[runner]` values; the merge station is meant for Opus.
- **`Waiting`**: an issue that needs nothing from a person but is not ready (a gate or build still running, CI pending, the
  PR not yet `CLEAN`, the heavy-step limit reached, the pass interrupted) is reported `waiting: <why>` and left for the next
  pass, which reads Linear, GitHub and the store again; nothing is written for it. A gate runs as a detached host
  process that a later pass polls and collects.
- One pass at a time: `implement.lock` beside the database; a pass that finds it held prints `another pass is running` and
  exits 0. Each live pass records a row in the database and prints an `Implement:` line (`N advanced, N handed back, N
  waiting`).
- Exit codes (`implement once`): 0 the pass finished (waiting issues included) or another pass holds the lock; 1 an error,
  or a stop (a Claude login, limit or interrupt in a station, a failed write); 2 refused (the owner, `[implement]`,
  `[implement.sonar]`, `[runner]`, the configuration, a linked worktree as `--root`, a missing host tool, usage); 130
  stopped by Ctrl-C or SIGTERM, between issues or before the next irreversible step.
- A pass killed at any step is resumable: every end state is a record, a PR, a branch or a store row the next pass
  recognises, and a repeat pushes, opens, comments and labels nothing twice. The pushes, `gh pr create|edit` and the
  evidence-branch push are the only effects that cannot be undone, each preceded by a fresh read.
- The gate's child environment is an allow-list (`PATH`, `HOME`, `LANG`, `E2E_PORT`, `DATABASE_URL`, `NODE_*`, `CARGO_*`,
  `RUSTUP_*`, `TMPDIR`): no Linear key, no App token, no `GH_TOKEN`. Residual risk, accepted: test-writer-written
  `build.rs`, proc macros and tests run on the host with that environment. Gates in a sandbox are phase 2f's.

First live pass: run `--dry-run` against the real issues, then set the owner and `[implement] enabled = true` and run
`treadle implement once --max 1`, watched, from the main checkout. A failure there is a bug to fix, not a reason to build
by hand around it. Roll back by setting `"implement": "skill"` again, between passes.

Schedule it with launchd (`treadle.implement.plist.example`, every 600 seconds) or cron, for example (`just`, `npm`,
`npx`, `docker`, `python3` and `lsof` must be on that `PATH`, `cargo-mutants` must be the file
`<tools_dir>/bin/cargo-mutants` (`tools_dir` defaults to `<main checkout>/.tools`), and `gh` logged in as the person):

```
*/10 * * * * cd /path/to/cityloom && PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin /path/to/treadle implement once --config /path/to/treadle.toml --root /path/to/cityloom >> /path/to/treadle-implement.log 2>&1
```

**Unproven until the first live pass.** The real adapters were only tested through fakes. In particular: the bundle
import under a real `sbx` (`sbx cp` in and out, and a bundle fetched out of a sandbox); a writing station under the guard
inside the sandbox; `gate.py docs` and `gate.py tests` run from a launchd or cron environment (database, Node, Chromium,
`cargo-mutants`); Docusaurus serve and Playwright screenshots under Treadle; the App-token push from a credential helper;
PR-body parity with the skill's; five issues at once with the heavy-step limit; killing a pass mid-gate; and `gh`
reaching its credential (keychain) under launchd.
