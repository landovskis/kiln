# Running the intake loop

The intake loop (the triage half of the `factory-intake` skill's job) takes the issues the queue returns, runs the triage
station on them in a sandbox and posts the `**Factory · ...**` records, labels and state moves to Linear. A feasible issue
gets the feasible label and moves to the working state, where it waits for the [plan loop](plan.md); the intake pass never
runs the planner.

- The daemon runs it only when the configuration has `[intake] enabled = true`. It stays off until the person turns it on
  for the first watched pass.
- In a dry run it writes nothing (no Linear write, no database row), takes no lock and runs no station; it prints what a
  pass would do.
- `[intake]` in `kiln.toml` (see `deploy/kiln.example.toml`): `enabled` (default off). It does not turn the plan loop on. A live pass also needs the `[runner]` and `[sandbox]` sections and Docker.
- A lock file `intake-<product>.lock` beside the database keeps two passes of a product from running at once (a unit is a
  product, or the root repository when there are no products); a pass that finds it held prints
  `another pass is running`. Each live pass records a row in the database's `intake_passes` table.
- A station failure writes nothing to Linear for that issue.

Before switching the owner to `"kiln"`, check that no issue sits between triage and plan (a `**Factory · triage:
feasible**` record written by the skill, with no `**Factory · plan**` yet): Kiln reads the record's three sections,
and one the skill wrote at that stage fails "the feasible record cannot be read" on every pass. It fails closed (nothing
is written for that issue), but the pass reports an error each time until a person plans the issue or removes the record. Let the
skill finish those issues first.

A pass whose API key the provider refuses, or that reaches Claude's usage limit, stops at that issue (nothing is written
for it, the rest of the pass is skipped) with an error; its row says `Claude login failed` or `Claude limit reached`. For a
refused key, correct the file `[sandbox] api_key_file` names, then run `docker restart kiln-proxy` between runs (the proxy reads
the key only when it starts, and a running station loses its access).

First live pass: run the daemon with `--dry-run`, then set `[intake] enabled = true` and watch the first pass. A failure
there is a bug to fix, not a reason to post. Roll back by setting `enabled = false` again, between passes.

## The `tests` flow is off

It stays off until it can prove tests under Bazel: its proof puts faults into the code with cargo-mutants, which needs a
Cargo manifest. An issue that triage judges to be of this flow (it asks only for tests) is labelled for review instead,
with a comment saying why, and the plan and implement loops hand back, the same way, one that is already marked.
`gate.py` has no `tests` or `faults` gate. What this guide says of the flow elsewhere describes code that is not reached.
