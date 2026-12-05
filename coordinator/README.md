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
