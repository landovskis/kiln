# The `tests` flow under Bazel Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Turn the `tests` flow back on for CityLoom: a ticket that asks only for tests of Rust code or Fluent messages is planned, built, proved against faults with `bazel test`, and merged.

**Architecture:** The gate writes a throwaway stub Cargo workspace outside the clone so `cargo mutants --list --json` can list Rust faults; `gate.py` regains its `tests` and `faults` gates (restored from git history, Bazel in place of Cargo); Kiln's Rust code for the flow, already present and unreached, is switched back on.

**Tech Stack:** Python 3 (standard library) for the gates, Rust for the loops, Bazel (CityLoom's), cargo-mutants 27.1.0 for listing only.

**Spec:** `docs/superpowers/specs/2026-12-28-tests-flow-under-bazel-design.md`. **Precondition:** phase 2 is merged (it is); there is no spike task: viability (how long a faulted `bazel test` takes) is learned on the first live run, and a gate that runs out of time fails closed; Stage 1 and Stage 2 of the delivery line are independent of this plan.

## Global Constraints

- Faults: `rust` and `ftl` only. `markup`, `css` and any Playwright spec are refused by the plan check.
- A fault is caught only by a test that ran and failed. A fault that does not build, is skipped, or is cut off by a limit is never a catch. A selected test missing from the results is "not run". No fault run at all fails the gate.
- A new test passes the proof if it caught at least one fault it ran; faults nothing caught and faults left out go to the PR's Unknowns.
- The stub manifest lives in the gate's scratch folder, never in the clone. Nothing a branch contains runs with network access; faults are listed from main's sources.
- cargo-mutants stays pinned at `27.1.0` (`MUTANTS_VERSION`), with `cargo` in the image for listing only.
- Test target of a fault: `//crates/<crate>:unit`, `//crates/streets/<crate>:unit` and the transit equivalent. Test names are the green gate's (`bazel_results.py`).
- Limits are constants in `gate.py` and start at the old values (`LIMITS` native 40, `DEADLINE` 30 min, `CAUGHT_ENOUGH` 3, `NATIVE_TIMEOUT` 60 s) and are tuned on the first watched live run (no spike precedes the build: the owner chose to measure on first use).
- Test-first; `just check` clean; gate scripts have tests under `factory/cityloom/scripts/` run by `just test`.

## Review Focus

- A faulted target that Bazel skips or does not build (arm64 host) scored as a catch: it must count as "not run".
- A `--test_arg` selector matching no test (Bazel runs nothing and passes): must show as "not run", not as a pass.
- A fault left applied after a crash or kill: `applied` puts the file back byte for byte, and a gate that finds a fault left by a stopped run refuses.
- A branch that narrows what `bazel test` runs (a `BUILD.bazel` edit): rules 1 and 2 and the listing guard still fail it.
- A plan that names a `markup`/`css` fault or adds a Playwright spec reaching the gate: refused at the plan check, never run.
- A crate the lister cannot list, or an `.ftl` fault no native test reads: the plan is refused with the reason, not silently proved by nothing.

---

### Task 1: Making faults (the lister and the faulted text)

**Files:**
- Create: `factory/cityloom/scripts/faults.py` (restore from `git show 3d0e23d^:factory/cityloom/scripts/faults.py`, keep `read_spec`, `entries`, `Fault`, `rust_faults`, `ftl_faults`, `make`, `take`, `applied`, `is_test_cfg`/`test_items`; delete the markup and CSS parts), `factory/cityloom/scripts/mutants_stub.py`, `factory/cityloom/scripts/test_faults.py`
- Modify: `factory/cityloom/scripts/rust_text.py` (take back what `faults.py` shared with it; no duplicate of `code_mask`)

**Interfaces:**
- Produces: `mutants_stub.write(repo: Path, scratch: Path) -> Path` (a workspace root in `scratch`: one manifest per directory under `crates/` that holds `src/lib.rs` or `src/main.rs`, each with a `src` symlink into `repo`, no dependencies, edition 2024); `faults.lister(repo, scratch) -> Callable[[list[str]], list[dict]]` running `cargo mutants --list --json --file <f>…` in the stub; `KINDS = ("rust", "ftl")`; `SpecError` for any other kind.

- [ ] **Step 1: Write the failing tests** in `test_faults.py`: `the_stub_names_a_package_per_crate_folder`, `the_stub_has_no_dependencies_and_symlinks_src`, `the_stub_is_outside_the_clone` (writing into the clone raises), `a_markup_entry_is_a_spec_error`, `a_css_entry_is_a_spec_error`, `an_ftl_fault_removes_a_message_a_placeable_or_renames_a_variable`, `applied_puts_the_file_back_byte_for_byte_on_error`, `rust_faults_skip_test_only_items` (a `#[cfg(test)]` function yields no fault), `the_lister_lists_a_function_through_the_stub` (skipped if `cargo-mutants` is absent).
- [ ] **Step 2: Run to verify fail:** `just test` (python part) — FAIL, modules missing.
- [ ] **Step 3: Implement** `mutants_stub.py` and the restored `faults.py` as above; the stub's per-crate `[lib]`/`[[bin]]` path follows which of `lib.rs`/`main.rs` exists.
- [ ] **Step 4: Run** `just test` — PASS. **Commit** `feat: list rust faults through a stub workspace`.

### Task 2: The `faults` gate (the plan's faults check)

**Files:**
- Modify: `factory/cityloom/scripts/gate.py` (a `faults` subcommand and `Gate.faults`), `factory/cityloom/scripts/test_gate.py`

**Interfaces:**
- Consumes: Task 1's `faults.make`, `faults.lister`. Produces: `gate.py faults --main <repo> --repo <repo> --faults <file>` exiting 0 when every entry yields at least one fault and the counts are within `LIMITS["native"]` (40), 1 with the problems listed, 2 when cargo-mutants is not at `MUTANTS_VERSION` or `cargo mutants --list` fails (the message names the install command in `kiln-runtime`'s `DEFAULT_SETUP`).

- [ ] **Step 1: Write the failing tests** (`test_gate.py`): `faults_passes_a_plan_whose_entries_all_yield_faults`, `faults_fails_an_entry_that_yields_none`, `faults_fails_more_than_forty_faults`, `faults_refuses_when_cargo_mutants_is_the_wrong_version`, `faults_refuses_a_markup_entry_with_the_reason`. Use a fake lister.
- [ ] **Step 2: Run** to see them fail. **Step 3: Implement** `Gate.faults` as `git show 3d0e23d^:factory/cityloom/scripts/gate.py` had it, without the `browser` flag. **Step 4: Run** — PASS. **Commit** `feat: the faults gate lists faults through the stub`.

### Task 3: The `tests` gate, rules 1 to 4

**Files:**
- Modify: `factory/cityloom/scripts/gate.py`, `test_gate.py`

**Interfaces:**
- Consumes: the green gate's `_listing_at`, `_run_tests`, `bazel_results`. Produces: `Gate.tests(base, faults_file, proved=None, brief=False) -> Report`: rule 1 (only tests changed: test files, test code, and the files a new test may need; phase 2's path lists), rule 2 (no test weakened, `_tests_kept`), rules 3 and 4 (the new tests are head's listing less base's; every test passes at head as green runs them; a new test that is ignored or skipped fails). The proof step is Task 5; here `Gate.tests` returns after rule 4 with `kept` unresolved.

- [ ] **Step 1: Write the failing tests:** `tests_fails_a_changed_product_file`, `tests_fails_a_changed_build_file`, `tests_fails_a_removed_test`, `tests_fails_a_new_test_that_is_ignored`, `tests_finds_the_new_tests_by_listing`, `tests_fails_a_branch_that_adds_no_test`, `tests_fails_a_failing_test_at_head`.
- [ ] **Step 2: Run** — FAIL. **Step 3: Implement** by restoring `_only_tests`, `_tests_kept`, `_run_tests` (Rust part only) from the old gate, with `bazel` listing instead of `cargo`; drop the Playwright parts. **Step 4: Run** — PASS. **Commit** `feat: the tests gate checks what a tests-only branch changed`.

### Task 4: The proof runner

**Files:**
- Modify: `factory/cityloom/scripts/gate.py`, `test_gate.py` file

**Interfaces:**
- Consumes: Tasks 1 and 3. Produces: `Gate._prove_native(tests, made, proof, report, prove)`: per fault, `faults.applied` then `bazel test --config=erase //crates/<crate>:unit --test_arg=<name>` for each pending test (those with fewer than `CAUGHT_ENOUGH` catches), outcomes read from the build event file (`bazel_results`): `failed` = caught; `ok` = not caught; target not built, skipped or the selected test absent = **not run**; build failure of the fault = `no_compile`; timeouts as `hung`. Faults beyond `LIMITS["native"]` or `DEADLINE` go to `left_out`. A test with no run, or catching nothing of those run, fails: `the new test <t> catches none of the <n> faults run`. `--proved <sha>` reuses a proof as before. `.ftl` faults run against the `unit` target of the crate that owns the file.

- [ ] **Step 1: Write the failing tests** with a fake Bazel: `a_failing_test_under_a_fault_is_a_catch`, `a_skipped_target_is_not_a_catch_and_is_not_run`, `a_selector_that_matches_no_test_is_not_run`, `a_fault_that_does_not_build_is_counted_not_caught`, `the_file_is_put_back_after_a_failed_run`, `no_fault_run_at_all_fails_the_gate`, `a_test_caught_three_times_is_not_run_again`, `faults_past_the_limit_are_left_out`, `a_stopped_run_leaves_a_note_and_the_next_gate_refuses` (the old `_note` mechanism), `an_ftl_fault_runs_the_owning_crates_unit_target`.
- [ ] **Step 2: Run** — FAIL. **Step 3: Implement** restoring `_prove`, `_ordered`, `_Proof`, `_note` from the old gate with Bazel as the runner; keep `LIMITS`, `DEADLINE`, `NATIVE_TIMEOUT` at the old values, each a named constant with a comment saying it was measured under Cargo and is to be re-measured on the first live run. **Step 4: Run** `just test` — PASS. **Commit** `feat: the tests gate proves each new test against faults under Bazel`.

### Task 5: The image carries the lister

**Files:**
- Modify: `crates/kiln-runtime/sandbox/Dockerfile`, `crates/kiln-runtime/sandbox/provision.sh`, `crates/kiln-runtime/sandbox/policy/kiln_test.rego` only if a rule names the tools

**Interfaces:**
- Produces: `cargo` (no rustup, no toolchain use beyond `cargo metadata`) and `cargo-mutants 27.1.0` on the image's `PATH`; the install runs at image build with network, never at gate time.

- [ ] **Step 1:** Add a test (`sandbox` Rust test or the image-build script's own check, whichever the folder already uses) that the Dockerfile pins `cargo-mutants` `27.1.0` and installs no rustup toolchain; see it fail.
- [ ] **Step 2:** Edit the Dockerfile to install `cargo` and `cargo-mutants --version 27.1.0 --locked`. **Step 3:** `just test`, `just lint`. **Commit** `feat: the sandbox image carries cargo-mutants for listing`.

### Task 6: The plan check refuses what the flow cannot prove

**Files:**
- Modify: `crates/kiln-runtime/src/intake/plan_check.rs`, `crates/kiln-runtime/src/gates/faults.rs` (doc comments and `DEFAULT_SETUP` unchanged), `crates/kiln-runtime/src/gates/cmd_sandbox.rs` (the `tests` step keeps working)

**Interfaces:**
- Produces: `check_plan(Flow::Tests, plan)` returns a problem naming the kind when `## Faults` holds a `markup` or `css` entry, and when `has_browser_test(plan)` is true (today only a problem for other reasons; now a refusal with the text "the tests flow cannot prove browser tests or markup and style faults yet: a person has to take this issue").

- [ ] **Step 1: Write the failing tests** in `plan_check.rs`: `a_tests_plan_with_a_markup_fault_is_refused`, `a_tests_plan_with_a_css_fault_is_refused`, `a_tests_plan_with_a_playwright_spec_is_refused`, `a_tests_plan_with_rust_and_ftl_faults_passes`.
- [ ] **Step 2:** `cargo test -p kiln-runtime plan_check::` — FAIL. **Step 3:** implement in `check_plan`. **Step 4:** PASS, `just lint`. **Commit** `feat: refuse tests plans the proof cannot cover`.

### Task 7: Switch the flow on

**Files:**
- Modify: `crates/kiln-runtime/src/intake/intake_text.rs` (remove `TESTS_FLOW_OFF`), `intake/pass.rs` (revert the `3d0e23d` hunks: the `Verdict::Feasible if r.flow == Flow::Tests` hand-back, the plan-side hand-back, the `panic!("the faults check was called")`; restore the faults-gate tests and `FakeFaults` from `git show 3d0e23d^`), `implement/pass.rs` (`allowed` removed, calls pass the step through), `implement/pass/tests.rs` (remove `implement_refuses_a_tests_issue`), `implement/pass/tests/flow.rs` and `tests_flow.rs` (remove the `#[ignore]` lines and module notes), `gates/cmd_sandbox.rs` tests, `docs/coordinator.md` (the "The `tests` flow is off" section becomes "The `tests` flow", with how to enable it and the browser/markup/CSS limit), `docs/design.md`, `deploy/kiln.example.toml`

**Interfaces:**
- Consumes: everything above. Produces: triage may choose `tests`; the plan loop runs the faults check; the implement loop runs the test-writer and the `tests` gate.

- [ ] **Step 1: Write the failing tests:** `a_tests_only_issue_is_planned_and_not_handed_back` (triage), `the_tests_flow_runs_the_faults_gate_and_a_pass_is_posted` (restored), `implement_runs_the_tests_flow_for_a_tests_issue`; delete the three that assert the flow is off.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime` — FAIL. **Step 3:** make the removals above; the un-ignored tests of `tests/flow.rs` now run and must pass or be fixed. **Step 4:** `just check` — PASS. First live pass is the owner's: `--dry-run`, then `--max 1`, watched. **Commit** `feat: the tests flow runs again`.
