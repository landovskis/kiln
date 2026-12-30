# Running the merge loop

The merge loop (the `factory-merge` skill's job, with the `integrate` agent's runbook as code, and no model) reads every
factory PR in review, merges the approved ones as one batch (an integration PR, one merge commit, one deploy), and posts
the records and hand-backs to Linear.

- The daemon runs it only when the configuration has `[merge] enabled = true`; a `[merge]` section with a bad key refuses
  too, naming each key. This is checked first, before the Linear token is used, the lock or the database. It stays off
  until the person turns it on for the first watched pass.
- **A person's approval only.** A PR is approved when a latest review of its current head is `APPROVED` by a person
  (`OWNER`, `MEMBER` or `COLLABORATOR`, not a bot, not the PR's author) and no reviewer's latest is
  `CHANGES_REQUESTED`. The product owner's acceptance does not approve a PR here: the report shows it as `accepted, waits
  for a person`. A review that cannot be read (a deleted account) holds that PR and blocks the dispatch.
- A batch is dispatched only once the deploy of the one before is recorded, as the skill says. A merged work item with a
  trusted `handed back (deploy)` record and no `deployFailed` label (a failure a person cleared) counts as acknowledged and
  does not hold the batch; while the label is on, it does, and so do an open stop, an incomplete read and a `main` whose newest
  Postsubmit run is not green, except for the open fix of the failed deploy that made it red (see
  [A failed deploy](deploy.md#a-failed-deploy)); an integration PR left
  open by an earlier pass is resumed (or closed, when nothing in it is approved now) instead of a new batch. A batch whose CI is still running is not waited on: the pass ends with `waiting for CI on #<B>` (a status line,
  no error), and the next pass reads GitHub again and resumes it. A batch that was interrupted is resumed the same way.
  Kiln does either only to an integration PR its database records it opened. Any other is left alone, whoever opened it,
  and nothing is batched while it is open: the pass reports an error until a person merges or closes it. The same
  holds after the database is lost, and for a PR whose record was never written (the pass was cut off as it opened it).
- A dry run does not need `[merge] enabled`, and may run from a linked worktree. It takes no lock, opens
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
- A live pass must be run with `--root` set to the **main checkout**: a linked worktree is refused, since the
  integration worktree is derived from it. Before a batch it checks the host: the GitHub App's key, `gh auth status` as
  the person, `just`, `npm` and `docker info`; one missing refuses the pass before anything is pushed.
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
  (see [Clearing a stop](#clearing-a-stop)). The search is kept in the database's `merge_bisects` table (one per repository),
  and the integration PRs it closes are noted in `merge_bisected` so that the recovery of a lost red report leaves them
  alone. A search the database cannot give back is dropped, and a red batch is handed back whole, as without a database.
- A lock file `merge-<product>.lock` beside the database keeps two passes of a product from running at once
  ([how the name is made](../products.md#lock-files)); a pass that finds it held prints
  `another pass is running`. Each live pass records a row in the database's `merge_passes` table and prints
  a `merge:` status line: the last pass and its outcome, or the open stop as `stopped at <step>: <reason>`.
- **Stops.** A batch the runbook cannot go on with (a failed step, for example `main`'s last deploy still running)
  records a stop and reports `Stopped at`, `Why` and `State left`. While a stop is open every pass still reads and
  records, but dispatches nothing and reports an error (`blocked by an open stop`). A person reads the state left, puts it
  right, and closes the stop (see [Clearing a stop](#clearing-a-stop)).
- **Interrupts.** On a stop signal the running command (`just test-host`, a read) is stopped with its process group, and no
  push, `gh pr create` or `gh pr merge` starts after the signal; the run ends with the state left said (`stopped by
  signal, nothing merged`) and resumable, a PR left open waiting for the next pass. What it does not: a push, a
  `gh pr create` or a `gh pr merge` already running is let finish (it is not rolled back, and its result is read and
  reported as always), and a second signal ends Kiln at once.
- The pushes and the merge are the only effects that cannot be undone. The merge is made as the person (`gh` without the
  App token) with `--match-head-commit`, only while `origin/main` is still where the batch started. `gh` and `git` reads
  have no timeout of their own.

First live pass: run the daemon with `--dry-run` against the real PRs, then set `[merge] enabled = true` and watch a pass
with a single approved PR. A failure there is a bug to fix, not a reason to merge by hand around it. Roll back by setting
`enabled = false` again, between passes, with no stop open (read its State left, put it right, [close it](#clearing-a-stop)
first) and no batch mid-run: an open Kiln stop lives only in Kiln's database, and the skill cannot see it.

The daemon's launchd job needs `just`, `npm` and `docker` on its `PATH`, and `gh` logged in as the person; no `GH_TOKEN` is
set for a merge, since the merge is the person's.

## Clearing a stop

Kiln has no command for this. When the state the stop left is put right, close it in Kiln's database (`db_path`), naming
the repository the stop is in:

```
sqlite3 <db_path> "UPDATE merge_stops SET cleared_at = unixepoch() WHERE cleared_at IS NULL AND repo = '<owner/name>';"
```

The next merge pass dispatches again. `SELECT repo, step, reason FROM merge_stops WHERE cleared_at IS NULL;` lists what is
open.

Kiln also notes each integration PR it merged over a red `main` (the `merge_over_red` table), so that a second red commit in a
row waits for a person (see [A failed deploy](deploy.md#a-failed-deploy)). A pass forgets one that GitHub has closed without a
merge. When GitHub can no longer say what became of one, every fix over a red `main` is held back with `the merges over a red
main could not be read`. `SELECT repo, pr FROM merge_over_red WHERE merge_sha IS NULL;` lists those still in question. Find out
whether the pull request merged:

- **It did not merge.** Delete its note:

  ```
  sqlite3 <db_path> "DELETE FROM merge_over_red WHERE repo = '<owner/name>' AND pr = <number>;"
  ```

- **It merged, but GitHub could not say so.** Do not delete the note, or Kiln forgets that the commit was merged over a red
  `main`. Fill in its merge commit (the full sha) instead:

  ```
  sqlite3 <db_path> "UPDATE merge_over_red SET merge_sha = '<merge commit>' WHERE repo = '<owner/name>' AND pr = <number>;"
  ```

Unproven until the first live pass: `batch.py` run by Kiln; `just db` (Docker) from a launchd or cron environment;
`npm ci`; the `gh` shapes of `pr checks --json`, `run list` and `api .../reviews`; `gh pr merge` as the person from a
process whose environment holds the App token; `<main checkout>/../worktrees/integration` as the shared worktree path
with a session that still uses it; under launchd, `gh` reaching its credential (keychain) from the agent's session. The integration-branch design has never been watched live on `main`, and Kiln
ports it faithfully (a bug in the runbook is ported with it); the **Resume** path for an open batch has never run live.
`Waiting` and Resume's re-proof recompute the batch on every pass, which costs minutes.
