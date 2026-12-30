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
- A lock file `intake.lock` beside the database keeps two passes from running at once; a pass that finds it held prints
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

## The `tests` flow

An issue that asks only for tests of code that already works. Its tests cannot be seen failing first, so the flow proves each
one another way: the plan names the code the tests guard, and the gate puts faults into that code and checks that the tests
fail. Triage records `Flow: tests`; the plan loop checks the plan's `## Faults` (`gate.py faults`) before it posts it; the
implement loop runs the test-writer and the tests gate (`gate.py tests`, in a gate sandbox), then review, evidence and the PR.
The evidence is the gate's report: no test is run again for it.

**Where the branch's code runs: on Kiln's side, only in sandboxes until a person approves the PR.** CityLoom's own CI (presubmit, on
`pull_request`) also runs the branch, from the moment the PR is open. The tests gate builds and runs it in a gate sandbox
with the network closed; the test-writer, the reviewer, the evidence check and the merge station each work in a station's sandbox. The host
runs none of it, and a tests gate that refuses is never answered by running `just setup` again. After the approval the merge loop
runs the batch's test suite on the host, network included, for this flow as for the others.

The host needs a working `bazel` for merged code only: `just setup` (CityLoom's is a `bazel run`), when the worktree is made and before
the branch has a commit, and the pre-implement hooks, which are the main checkout's. A hook starts in the issue's workspace, so it must
not build there: CityLoom's changes to the main checkout first.

**A person reviews every pull request of this flow.** The proof has known holes (below), and a test that slips through one
looks proved. The merge loop merges only on a person's approval: read the new tests before giving it.

### Turning it on

The flow has no setting of its own: the loops' switches decide. With `[intake] enabled`, `[plan] enabled` and
`[implement] enabled` true, an issue triage judges to be of this flow is worked like any other. To keep the flow off, keep those loops
off. It needs, besides what the loops need:

- `[implement.gate_sandbox]`, where the gate runs, and `[implement] gate_tests_timeout_min` (default 120), which ends a gate
  that takes longer: the proof is then not finished and nothing passes.
- cargo-mutants 27.1.0 twice. For the plan's check, which runs on the host: in the main checkout,
  `cargo install cargo-mutants --version 27.1.0 --locked --root .tools` (or the same version on `PATH`, with `cargo`); without it
  the issue is handed back with the needs-setup label and that command. For the gate: in the sandbox image, which
  carries it with Debian's `cargo`, so an older image must be built again (`crates/kiln-runtime/sandbox/build-image.sh`); a
  missing one there is a hand-back for review that says so. Both only list faults; neither builds anything.
- A CityLoom whose `main` has what the gates run. At `53c91000` (2026-12-29) it has no `scripts/ci/bazel_complete.py`, and its recipe is
  `check-format` where the red, green and tests gates run `just format-check`: until one side changes, those gates fail every head.

First live pass, which is the owner's and has not been made: run the daemon with `--dry-run`, then enable the loops one at a time
and watch the first pass of each. Nothing here has run against a live Bazel, Linear or sandbox image. What that pass has to show:

- the image builds (it never has been), and `cargo mutants --list` works in it with Debian's `cargo`;
- how long a faulted `bazel test` takes. The limits of `gate.py` (`LIMITS`, `DEADLINE`, `NATIVE_TIMEOUT`, `BUILD_TIMEOUT`, `REPEATS`,
  `CATCH_RUNS`) are Cargo-era values or guesses. If they are too short, faults are cut off, and a test left
  without a catch fails the gate;
- that a test's name selects it (`--test_arg`), and what an arm64 host skips: both show as "not run" in the report;
- what the test-writer can run. Its sandbox is not provisioned as the code flow's is, so Bazel may not be able to fetch there
  and the tests then run for the first time in the gate.

### What it proves

The gate first checks that the branch only adds tests: no product code, no existing test or test helper changed, nothing that decides
what a check runs. Every test must pass, built as CI builds it. Then, for each new test:

1. It passes ten times alone, and once with only a comment added to each file to be faulted.
2. For each fault, the gate changes one span of one file, runs `bazel test --config=erase //crates/<crate>:unit` (the crate's own
   path, such as `//crates/streets/<crate>:unit`) with the new test selected, and puts the file back. A **catch** is the test running and failing, three times in a row.
3. A test with no catch fails the gate. It goes back to the test-writer once, then to the planner once for other faults, then to a
   person.

A fault that does not build, hangs, or is not run (its target skipped, no test selected, in no new test's crate, cut off by a limit) is
never a catch. The PR lists these under Unknowns, with the faults no test caught. At most 40 faults are run.

The faults are those cargo-mutants lists for a Rust function, and for a Fluent message: the message or a placeable removed, a variable
renamed.

### What it cannot do

**Refused, and in the end a person's.** These fail safe: they cost a person's time, not a false proof.

- Browser tests, and faults in markup or styles. The plan check says: "the tests flow cannot prove browser tests or markup and
  style faults yet: a person has to take this issue".
- A plan for a repository that is not the product's primary: "tests-flow plans for a secondary repository are not supported yet".
- A new test that reads files or starts a process, or calls a function of its crate that does: it could fail under a fault by reading the
  faulted file, without running the code. The rule goes by names, so it refuses more than it must. Run over the 7166 tests CityLoom has at
  `53c91000` (48 crates), it refuses 206 for what their own text reads and 18.1% of the rest for what they call. That is uneven: `streetmodel_builder`, `transitmodel_builder` and `api` 94 to 97%, `store` 21%,
  `junction` and `report_pdf` 0%. In the first three, expect almost every issue to come back.
- A new test that calls a macro other than the standard library's value macros (`assert_eq!`, `vec!`, `format!` and the like). `json!`,
  `include_str!`, `date!` and `env!(CARGO_MANIFEST_DIR)` are refused, though CityLoom's tests use them: a macro can expand to
  anything. The list is narrow on purpose; widening it is a decision for the owner.
- A new test that needs a helper, or a new dependency.
- A fault in a file that is not a source file under `crates/` (`.rs` for Rust, `.ftl` for Fluent, in plain characters, at most 200): the plan's
  check reads the file on the host, so neither it nor the gate takes a path that could lead out of the repository. The planner is asked
  once more, then the issue is handed back.
- What cannot get better by itself: a plan whose faults could not be checked three times in a row, a plan with no `## Faults`, and a gate that
  passes twice with a full report that cannot be read.
- A new test, or a helper it calls, with `File::` or `Command::` inside a string, or that uses a type of that name which opens nothing (a
  protocol's `Command`, renamed or not): refused though it reads no file.

**Not seen, and so wrongly credited.** A new test that reads the faulted file in one of these ways can pass its proof while it exercises
no code. This is what to look for in review:

- a type alias (`type F = File;`), or a rename imported from another file (`pub use tokio::process::Command as Cmd;`);
- another crate's file functions under a name the rule does not know (`use tokio::fs as tfs;`, `fs_err::read(..)`);
- a function that reads files, used as a value (`let f = sources; f()`), renamed by a `use ... as` that the test module already has,
  or generated by a macro;
- a method of a type that reads files (`x.load()`): no method call is refused;
- a constant or static that holds a file's text. Every CityLoom crate with Fluent messages has one (22 at `53c91000`: `pub const RESOURCES`, made with
  `include_str!`), so a test asserting on `RESOURCES.en` would "catch" any fault in that file;
- a dependency that reads a file on the test's behalf.

Also not seen:

- an old test weakened by a new one: through state they share, since they run in one process, or by a new test's or module's name that
  shadows what an old test of a child file takes with `use super::*`, or what a `macro_rules!` body of another file names (the name is
  looked for only in the file it is added to);
- what a new test does besides: it may start a process, try the network (closed in the gate's sandbox, so a test that ignores the failed
  connection passes there and connects wherever it runs later: CI, a developer's machine), or run SQL from a folder it adds
  (`#[sqlx::test(migrations = .., fixtures(..))]`) on the shared Postgres;
- whether a kept proof was ever made. After a rebase that changes nothing the proof rests on, the faults are not run again: Kiln passes
  `--proved` with the head of its last `tests` record, and the gate takes its word. Kiln copies what that record shows of the faults into the
  new one. The rebase leaves that head on no branch, so Kiln (never the branch) keeps it at `refs/kiln/proved/<issue>` in the main checkout's
  repository, which the sandbox's clone carries; the deploy loop deletes the ref with the issue's worktree and branch. If the ref could not
  be written, the clone lacks the head and the tests are proved again. An issue that ends without a deploy keeps its ref until it is deleted
  by hand (`git update-ref -d`);
- a test that attacks its own gate. **The gate and the branch's tests run as the same user in the sandbox.** The gate deletes the faults' file once
  it has read it, before anything of the branch runs, but a test can still see the faulted source while it runs under a fault, the gate's note
  of the fault (`factory-faults.json` in the clone's git folder) and the gate's own process (`/proc`), and it can write what the gate reads
  back: Bazel's event files and logs, the full report in `/tmp/gate-out`, the clone's `.git`. The PASS line and the exit code still come from
  the gate's process, and the text rules above refuse a new test that reads files or starts a process under the names they know. Running the
  tests as a user of their own is left for a second phase.

A report longer than 60,000 characters is cut in the record (`[cut]`), and the evidence check then calls it a gap.
