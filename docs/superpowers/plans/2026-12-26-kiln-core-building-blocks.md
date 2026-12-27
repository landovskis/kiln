# kiln-core Building Blocks Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** kiln-core holds only what any loop is built from; the rules of the specific loops live in `kiln-runtime`.

**Architecture:** First put the shared building blocks into kiln-core and relocate the two types that staying interfaces need. Then move the 21 rule modules out, dependents before what they depend on, so every commit builds. No behaviour changes.

**Tech Stack:** Rust 2024, Cargo workspace, `just`, proptest, jsonschema.

**Spec:** `docs/superpowers/specs/2026-12-26-kiln-core-building-blocks-design.md`

## Global Constraints

- One branch. Each commit builds and passes its tests. `just check` passes, warnings are errors.
- No loop changes what it does, reads, writes or posts.
- No gate, guard or import check becomes weaker, and none of its tests is dropped.
- kiln-core gains no I/O. `place` and what it needs stay in kiln-core (`kiln-api` is compiled to WebAssembly).
- New traits keep the signatures of the ones they replace.
- Move files with `git mv`, so history follows them. Do not reformat or tidy moved code beyond paths.
- Every commit message ends with the attribution line this session uses.

## Review Focus

- A moved file with no `mod` line: it compiles, and its tests silently stop existing. Expected: the list of test names never loses one (the check in Task 0).
- A moved guard that becomes dead code because only its tests call it. Expected: it is never deleted or hidden under `#[cfg(test)]` to silence the warning; stop and report it, since production was already not calling it or a caller was lost.
- Saved proptest failures for the import checks left behind. Expected: they are replayed from their new place (Task 7).
- A change to `main` in a module that has moved (`ci.rs` has one already). Expected: the change is carried into the new file, not lost in conflict resolution (Tasks 0 and 9).
- A `Bad` or `Wasted` station reply reaching intake, plan or ideate. Expected: handled exactly as `Failed` (Task 1).

## How every move task works

Used by Tasks 5 to 8.

1. `git mv` each file as the task's table says, and add its `mod` line to the folder's `mod.rs` (`pub(crate) mod name;`). Remove its line from `crates/kiln-core/src/lib.rs`.
2. In the moved file: `crate::x` becomes `kiln_core::x` when `x` stays in core, and `crate::<folder>::<new name>` when `x` has moved.
3. Elsewhere in `kiln-runtime`: `kiln_core::<old>` becomes `crate::<folder>::<new>`. Check grouped imports (`use kiln_core::{…}`) too.
4. Doc comments that name the old path are updated.
5. A dependency the moved code needs is added to `crates/kiln-runtime/Cargo.toml` at the version kiln-core has. Task 9 removes what kiln-core no longer uses.
6. Dead-code warnings (the binary reports unused `pub` items): delete an item only if just its own test used it and it guards nothing; otherwise `#[cfg(test)]`. See Review Focus for guards. Note each one in the commit body.
7. Run the name check from Task 0, then `just lint` and `just test`. Expected: no missing names, no warnings, all pass. Commit.

## New paths

| Old `kiln_core::` | New `crate::` |
| --- | --- |
| `deploy` | `deploy::rules` |
| `merge_plan`, `gates`, `ci` | `merge::plan`, `merge::gates`, `merge::ci` |
| `implement`, `implement_answers`, `implement_text` | `implement::rules`, `implement::answers`, `implement::text` |
| `code_answers`, `accept`, `accept_record`, `accept_verdict`, `pr_text` | `implement::` same name |
| `import_check`, `import_rules`, `rust_text` | `implement::` same name |
| `triage`, `intake_text`, `plan_check`, `plan_repo` | `intake::` same name |
| `queue` | `intake::queue_rules` |
| `ideate` | `ideate::proposals` |

---

### Task 0: Rebase and record the baseline

**Files:** none committed.

**Interfaces:**
- Produces: `$BASE`, the sorted list of test names before any change, used by every later task.

- [ ] **Step 1:** `git fetch origin && git rebase origin/main`. Expected: clean (the branch holds only docs).
- [ ] **Step 2:** Run `just check`. Expected: pass. If it fails, stop and report: the failure is not this change's.
- [ ] **Step 3:** Save the baseline:

```bash
cargo test --workspace -- --list 2>/dev/null | grep -v ' - ' | sed -n 's/: test$//p' | sed 's/.*:://' | sort > target/test-names.base
```

**The name check** used later:

```bash
cargo test --workspace -- --list 2>/dev/null | grep -v ' - ' | sed -n 's/: test$//p' | sed 's/.*:://' | sort | comm -23 target/test-names.base -
```

Expected: no output (no baseline name is missing; new names are fine). A name is listed once per copy, so a lost duplicate shows too.

---

### Task 1: One `Stop`, one station `Reply`

**Files:**
- Create: `crates/kiln-core/src/station.rs`
- Modify: `crates/kiln-core/src/lib.rs`
- Modify: `crates/kiln-runtime/src/intake/pass.rs`, `implement/pass.rs`, `implement/real.rs`, `implement/real/owner.rs`, `ideate/mod.rs`, `ideate/pass.rs`, `loops/ideate.rs`, `merge/station.rs`, `main.rs`, and the tests that name `Ran` or `Stop`
- Test: the test modules of `intake/pass.rs` and `ideate/mod.rs`

**Interfaces:**
- Produces: `kiln_core::station::Reply<T>`, deriving `Debug, Clone, PartialEq, Eq`, with `Done(T)`, `Bad(String)`, `Failed(String)`, `Wasted(String)`, `Stop(kiln_core::task::Stop)`. Its doc comment is that of `implement::pass::Ran` today.
- Removes: `intake::pass::Ran`, `intake::pass::Stop`, `implement::pass::Ran`. `STOP_LOGIN` and `STOP_LIMIT` stay where they are.

- [ ] **Step 1: Define `Reply`**, and replace the two `Ran<T>` and the second `Stop` with it and `kiln_core::task::Stop`. Where intake, plan or ideate match a reply, write one arm `Reply::Failed(why) | Reply::Bad(why) | Reply::Wasted(why)` doing what `Failed` does today. In `intake/pass.rs` the `TaskRan` alias for `task::Ran` can stay.
- [ ] **Step 2: Add the tests.** In `intake/pass.rs`, `a_bad_or_wasted_triage_reply_is_a_failed_run`: with `FakeStations` answering `Reply::Bad("x".into())`, then `Reply::Wasted("x".into())`, the run's `ran` is `TaskRan::Failed("x".into())`, its `ended` is `Ended::FailedAt { task: TRIAGE_TASK, why: "x".into() }`, and the writer recorded the same writes as for `Reply::Failed("x".into())`. In `intake/pass.rs`, `a_bad_or_wasted_plan_reply_is_a_failed_run`: the same three assertions with `PLAN_TASK`. In `ideate/mod.rs`, `a_bad_or_wasted_reply_ends_like_a_failed_one`: the outcome for `Bad("x")` and for `Wasted("x")` equals the outcome for `Failed("x")`.
- [ ] **Step 3:** `just lint && just test`. Expected: pass. Then the name check.
- [ ] **Step 4: Commit** `refactor: one station reply and one Stop in kiln-core`.

---

### Task 2: `RunRecorder`

**Files:**
- Modify: `crates/kiln-core/src/run.rs`, `crates/kiln-runtime/src/store/runs.rs`, `crates/kiln-runtime/src/main.rs`
- Test: the test module of `store/runs.rs`

**Interfaces:**
- Produces, in `kiln_core::run`:

```rust
pub trait RunRecorder {
    fn record_run(&self, repo: &str, phase: &str, at: i64, run: &RunView) -> Result<(), String>;
}
```

- [ ] **Step 1: Write the failing test** `a_run_saved_through_the_recorder_reads_back`: open a store as the neighbouring tests do; through `&dyn RunRecorder`, record `RunView { item: "CLM-1", ended: &Ended::Finished, tasks: vec![] }` for `"o/r"`, `"deploy"`, `5`; assert `Ok(())` and that the store's reader of loop runs returns one run with that item and `Ended::Finished`.
- [ ] **Step 2:** `cargo test -p kiln-runtime a_run_saved_through_the_recorder`. Expected: FAIL to compile, `RunRecorder` not found.
- [ ] **Step 3:** Add the trait; implement it for `Store` over `record_loop_run` (drop the id, error to `String`). Make `trait PassLog: RunRecorder` in `main.rs`, remove its own `record_run`, and split the test fake `FakeLog` into the two impls. `deploy/pass.rs` keeps calling `Store` directly.
- [ ] **Step 4:** `just lint && just test`. Expected: pass. Name check.
- [ ] **Step 5: Commit** `refactor: RunRecorder in kiln-core`.

---

### Task 3: `FaultsCheck` and `StaleInfra`

**Files:**
- Create: `crates/kiln-core/src/faults.rs`
- Modify: `crates/kiln-core/src/lib.rs`, `crates/kiln-core/src/sandbox.rs`
- Modify: `crates/kiln-runtime/src/gates/faults.rs`, `sandbox/stale.rs`, `sandbox/docker_net.rs`, and every importer (`grep -rnwE 'FaultsCheck|FaultsOutcome|StaleInfra|Swept' crates/kiln-runtime/src`)

**Interfaces:**
- Produces: `kiln_core::faults::{FaultsCheck, FaultsOutcome}`: `fn check(&self, plan: &str, browser: bool) -> FaultsOutcome;` with `Passed`, `Failed(String)`, `NeedsSetup(String)`, `Unavailable(String)`, deriving `Debug, PartialEq, Eq`.
- Produces: `kiln_core::sandbox::{StaleInfra, Swept}`: `fn sweep(&self) -> Swept;` with `Swept { pub removed: Vec<String>, pub problems: Vec<String> }`, deriving `Debug, Default, Clone, PartialEq, Eq`.
- `GateFaults` and `DockerStale` stay where they are.

- [ ] **Step 1:** Move the four definitions with their doc comments; delete the old ones and repoint the importers. No new behaviour, so no new test.
- [ ] **Step 2:** `just lint && just test`. Expected: pass. Name check.
- [ ] **Step 3: Commit** `refactor: FaultsCheck and StaleInfra in kiln-core`.

---

### Task 4: `Candidate` and `CheckLine` join their interfaces

**Files:**
- Modify: `crates/kiln-core/src/{tracker.rs,queue.rs,code_host.rs,gates.rs}` and the runtime importers of the two types

**Interfaces:**
- Produces: `kiln_core::tracker::Candidate` and `kiln_core::code_host::CheckLine`, fields and derives unchanged. `parse_check_lines` and `judge_checks` stay in `gates` and import `CheckLine`.

- [ ] **Step 1:** Move the two structs with their doc comments; `queue` and `gates` import them. Do not leave re-exports behind.
- [ ] **Step 2:** `just lint && just test`. Name check.
- [ ] **Step 3: Commit** `refactor: types of the tracker and code host interfaces live with them`.

---

### Task 5: Move the deploy and merge rules

Follow **How every move task works**.

| From `crates/kiln-core/src/` | To `crates/kiln-runtime/src/` |
| --- | --- |
| `deploy.rs` | `deploy/rules.rs` |
| `merge_plan.rs` | `merge/plan.rs` |
| `gates.rs` | `merge/gates.rs` |
| `ci.rs` | `merge/ci.rs` |

- [ ] **Step 1:** `git mv crates/kiln-core/tests/fixtures/ci-*.log crates/kiln-runtime/tests/fixtures/` and fix `merge/ci.rs`'s `include_str!` paths (`../../tests/fixtures/…`).
- [ ] **Step 2:** Move the four modules. Add `regex = "1.13.2"` to kiln-runtime. `merge_plan`'s tests still use `kiln_core::implement_text` until Task 6.
- [ ] **Step 3:** Name check, `just lint && just test`, commit `refactor: move the deploy and merge rules to kiln-runtime`.

---

### Task 6: Move the implement rules

Follow **How every move task works**.

| From `crates/kiln-core/src/` | To `crates/kiln-runtime/src/implement/` |
| --- | --- |
| `implement.rs` | `rules.rs` |
| `implement_answers.rs` | `answers.rs` |
| `implement_text.rs` | `text.rs` |
| `code_answers.rs`, `accept.rs`, `accept_record.rs`, `accept_verdict.rs` | same names |
| `pr_text.rs`, `pr_text/owner.rs` | same names |

- [ ] **Step 1:** Add `[dev-dependencies] jsonschema = { version = "0.64.1", default-features = false }` to kiln-runtime (the answer modules' schema tests). Schema paths built from `CARGO_MANIFEST_DIR` keep working: both crates sit at the same depth.
- [ ] **Step 2:** Move the modules. `implement_text` keeps importing `kiln_core::intake_text` until Task 8. Update the tests in `sandbox/claude_cmd.rs` and `sandbox/runner.rs` that import these modules.
- [ ] **Step 3:** Name check, `just lint && just test`, commit `refactor: move the implement rules to kiln-runtime`.

---

### Task 7: Move the import checks

Follow **How every move task works**. These decide what may leave a sandbox: move them, change nothing in them.

| From `crates/kiln-core/` | To `crates/kiln-runtime/` |
| --- | --- |
| `src/import_check.rs`, `src/import_rules.rs`, `src/rust_text.rs` | `src/implement/`, same names |
| the `import_check` properties in `tests/properties.rs` | `src/implement/import_properties.rs`, a `#[cfg(test)] mod` |

- [ ] **Step 1:** Add to kiln-runtime `proc-macro2 = { version = "1.0.107", default-features = false, features = ["span-locations"] }` and, under dev-dependencies, `proptest = "1.12.0"`.
- [ ] **Step 2:** Move the three modules. `GATE_PY` stays `concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/factory/gate.py")`.
- [ ] **Step 3:** Move the properties from `mode()` to the end of the file, with their strategies and helpers, into `import_properties.rs`. The `activity` and `redact` properties stay in core.
- [ ] **Step 4:** Carry the saved failures: copy the lines of `crates/kiln-core/tests/properties.proptest-regressions` that belong to the moved properties to `crates/kiln-runtime/src/implement/import_properties.proptest-regressions`, point the moved `config()` at that file, and remove those lines from core's. If a line's property cannot be told from its `shrinks to` comment, keep it in both files.
- [ ] **Step 5:** `test -s crates/kiln-runtime/src/implement/import_properties.proptest-regressions && cargo test -p kiln-runtime import_properties`. Expected: pass. Proptest says nothing when it finds no saved file, so also check by eye that the path `config()` builds is that file's. If core's file held no case of the moved properties, there is nothing to copy: skip the `test -s`.
- [ ] **Step 6:** If a CityLoom checkout is at hand, run `just test` with `CITYLOOM_ROOT` naming it, so the test that reads that repository runs. Say in the commit body whether it ran.
- [ ] **Step 7:** Name check, `just lint && just test`, commit `refactor: move the import checks to kiln-runtime`.

---

### Task 8: Move the intake and ideate rules

Follow **How every move task works**.

| From `crates/kiln-core/src/` | To `crates/kiln-runtime/src/` |
| --- | --- |
| `triage.rs`, `intake_text.rs`, `plan_check.rs`, `plan_repo.rs` | `intake/`, same names |
| `queue.rs` | `intake/queue_rules.rs` |
| `ideate.rs` | `ideate/proposals.rs` |

- [ ] **Step 1:** Move the modules and repoint the importers, `implement/text.rs` and `implement/accept.rs` included.
- [ ] **Step 2:** Name check, `just lint && just test`, commit `refactor: move the intake and ideate rules to kiln-runtime`.

---

### Task 9: Manifests, documents, final check

**Files:**
- Modify: `crates/kiln-core/Cargo.toml`, `docs/design.md`, `CLAUDE.md`, `crates/kiln-runtime/CLAUDE.md`, `docs/superpowers/specs/2026-12-17-tasks-gates-guards-design.md`, `docs/superpowers/specs/2026-12-26-kiln-core-building-blocks-design.md`

- [ ] **Step 1:** From kiln-core's manifest remove `proc-macro2`, `toml` and the `jsonschema` dev-dependency; keep any that `cargo build -p kiln-core --all-targets` shows is still needed. `chrono`, `hmac`, `regex`, `serde_json`, `sha2` and `proptest` are expected to stay.
- [ ] **Step 2:** Documents: `docs/design.md` (crate table, and each statement that a rule is in kiln-core, among them `place`, `judge` and the interfaces); root `CLAUDE.md` line "`kiln-core`, the pure decisions" becomes "`kiln-core`, what any loop is built from"; `crates/kiln-runtime/CLAUDE.md` (the folder table names the rules each folder now holds, and says rule modules do no I/O); a note in the 2026-12-17 design that pure gates live beside their loop; the spec's status becomes built.
- [ ] **Step 3:** `grep -rnE 'kiln_core::(accept|ci|code_answers|deploy|gates|ideate|implement|import_|intake_text|merge_plan|plan_|pr_text|queue|rust_text|triage)' crates docs/design.md docs/coordinator.md`. Expected: no output.
- [ ] **Step 4:** `git fetch origin && git rebase origin/main`. For each file `main` changed that this branch moved, confirm the change is in the new file (`git log -p HEAD..origin/main -- <old path>` before rebasing). Rerun the baseline commands of Task 0 on `origin/main` if it gained tests.
- [ ] **Step 5:** `just check`, then the name check. Expected: pass, and only names of items listed as deleted are missing.
- [ ] **Step 6: Commit** `docs: kiln-core holds the loop building blocks`.
