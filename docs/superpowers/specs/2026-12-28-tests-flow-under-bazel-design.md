# The `tests` flow under Bazel (phase 3)

Status: draft 2026-12-28, awaiting approval. Builds on phase 2 (`2026-12-27-gates-under-bazel-design.md`, merged), which
turned the flow off.
Facts about CityLoom are as of phase 2's `main` (`fe3ce8c8`); no CityLoom checkout was available while this was written,
so every timing below is still to be measured.

## Intent

Some tickets ask only for tests of code that already works. Their tests cannot be shown failing first, so the flow proves
each new test another way: it puts a fault into the code the plan names, runs the new tests and takes the fault back. A
test that catches no fault proves nothing. Phase 2 removed the proof (it ran `cargo-mutants` and `cargo test`) and handed
such tickets to a person. Phase 3 brings the flow back for CityLoom as it is now: Bazel only, no Cargo manifest.

## Goals

- A ticket that asks only for tests of Rust code or Fluent messages is planned, built, proved and merged without a
  person, as before phase 2.
- The proof is as strong as before: a test that catches none of the faults run fails the gate.
- Nothing a branch contains runs with network access, and nothing a branch contains decides what the gate builds
  (phase 2's rule).

## Non-goals

- Markup faults (the `view!` of a component), CSS faults and browser specs. Each is proved only through the wasm build
  and Playwright (the old gate ran a CSS fault through the browser tests alone), about 64 s per fault under Cargo. A
  ticket whose plan needs one goes to a person, with a comment saying why. A follow-up design.
- A Cargo repository, or any Cargo manifest in the clone.
- Making CityLoom build on Linux arm64 (phase 2's constraint stands).

## Anti-goals

- A proof that passes because a fault was not built, was skipped or ran fewer tests than the branch has.
- A test the branch weakens, removes or stops building getting through (phase 2's listing guard stays in force).

## Approaches

1. **The old design with a new runner (chosen).** The gate writes a throwaway `Cargo.toml` outside the clone, one member
   per crate folder, with no dependencies. `cargo mutants --list --json` lists the Rust faults from it (tried offline,
   with a dependency that does not exist: it lists correctly). Everything else stays: the plan's `## Faults`, one span of
   one file replaced and put back byte for byte, the planner's one revision. The tests run with `bazel test`.
2. **A lister of our own.** No cargo-mutants, but a Rust parser to write and keep right for a tool that already lists.
3. **No fault proof.** Passing tests that were never seen failing prove nothing, which is the gap the flow exists to
   close.

## Design

**The gates.** `gate.py` gets its `tests` and `faults` gates back from history (`git show 3d0e23d^:factory/cityloom/scripts/gate.py`
and `faults.py`), changed as follows. Rules 1 and 2 (only tests changed; no test weakened) and `--proved` (a proof kept
while nothing it covered changed) are as they were, with phase 2's path lists. Rules 3 and 4 (the new tests, all passing)
use the green gate's own Bazel listing and `bazel_results.py`, not `cargo test`.

**One fault.** Apply the fault, `bazel test --config=erase` the crate's test target with the new tests selected
(`--test_arg=<name>`), read each test's outcome from the build event file, take the fault back (a `finally`, as
`applied` does). A fault that does not build is dropped and counted. A test that is skipped or not built is **not** a
catch: it counts as "not run" and a test with no run at all fails the gate. A fault is caught only by a test that ran and
failed.

**Listing.** The stub manifest is written by the gate into its scratch folder, never into the clone, and lists only
`crates/*` folders that hold Rust sources; `--file` selects the named files. It runs on main's sources (the branch only
adds tests). `cargo mutants` and `cargo` come back to the image for listing only; neither builds anything. The pinned
version stays 27.1.0 unless a crate turns out not to list (then that crate's faults are a person's and the plan check says so).

**Which kinds.** The plan's `## Faults` may name `rust` and `ftl` entries. A `markup` or `css` entry, or a plan that adds
a Playwright spec, is refused by the plan check (`intake/plan_check.rs`, Rust) with a message saying the flow cannot prove
it yet; the loops then hand the issue to a person as they do today. An `ftl` fault is run against the native test
targets that load the real `.ftl` files (found with `bazel query`); if none does, `ftl` joins the refused
kinds.

**When a fault cannot run.** The old rule stands. A new test passes the proof if it caught at least one fault it ran, and
fails if it caught none. A fault that does not build, is skipped (arm64) or is cut off by `LIMITS` or the deadline is never
a catch; it goes to the PR's Unknowns with the faults nothing caught. A selector that matches no test (Bazel passes an
unknown `--test_arg` and runs nothing) shows as a selected test missing from the results, and counts as "not run". If no
fault ran at all, the gate fails.

**Where it runs.** All faults of one gate run share one output base and the flags of the green gate (`--config=erase`
is its flag), so the first fault pays the cold build and the rest are incremental. Test names are the green gate's
(`bazel_results.py`), and the plan's `## Tests` section uses them.

**What changes in Kiln.** Rust: the triage text that sends a `tests` issue to review (`intake/intake_text.rs`,
`TESTS_FLOW_OFF`), the plan and implement loops' refusal (`implement/pass.rs` `allowed`, the plan loop's), the plan
check's refusal of `markup`/`css`/Playwright, and the sandbox's `tests` step (`gates/sandbox.rs`), which becomes live
again. Python: the gates and the lister above. Docs: the guide's "`tests` flow is off" section.

**Switching on.** Triage may choose `tests` again, and the plan and implement loops stop handing such issues back. There is
no new setting: the loops' own `enabled` switches decide, and the guide says to turn them on after a watched `--max 1` run.

**Limits.** Fault counts, the deadline, the per-test timeout and the "caught enough" count (`LIMITS`, `DEADLINE`,
`CAUGHT_ENOUGH`, `NATIVE_TIMEOUT`) start at their old values and are re-set from a measurement on CityLoom.

## Found on CityLoom `7d58afa0` (read-only, 2026-12-28)

- Every crate has one test target, `unit` (`bazel/crate.bzl`, `cityloom_unit_test`), so a fault in `crates/<crate>/src/...`
  maps to `//crates/<crate>:unit`; crates nested under `crates/streets` and `crates/transit` are
  `//crates/streets/<crate>:unit`. Tests live in the crates' own sources (`tests.rs`, `*_guard.rs`, `testing.rs`).
- No crate has a `build.rs` or a Cargo manifest.
- A stub workspace of 33 manifests (a name, an edition and a `src` symlink each, no dependencies) lists **42,372** Rust
  faults through `cargo mutants --list --json` in one run. The stub is the whole of what the lister needs.
- Fluent files are compiled into their crate with `include_str!` (`i18n/en.ftl`, `i18n/fr.ftl`, `RESOURCES`), and each
  crate's own `tests.rs` can read them (the share crate's parity test does), so a native `unit` target does exercise
  them: `ftl` stays in.
- Not yet measured: the time of a faulted `bazel test`, and what the arm64 host does with it.

## Measured on first use, not before

The owner chose to build without a timing spike. Four things are therefore learned on the first watched live run
(`--dry-run`, then `--max 1`), and the design says what happens until then:
1. **Time per fault.** `LIMITS`, `DEADLINE` and `NATIVE_TIMEOUT` start at the Cargo-era values. If a faulted `bazel test`
   is far slower, the deadline cuts the proof short and the gate fails closed ("faults left out"): safe, and the owner
   then re-sets the constants. Nothing in the gate depends on the numbers being right.
2. **Test names.** How a test name maps to `--test_arg` for `//crates/<crate>:unit`. A selector that matches no test shows
   as "not run", so a wrong mapping fails closed too.
3. **Test-only files.** Whether the lister's faults in `tests.rs` and `*_guard.rs` are left out, as the old
   `without_test_code` did (the restored code keeps that filter), and that a Fluent fault fails a crate's parity test.
4. **The arm64 host.** Bazel skips, not fails, targets CityLoom does not build there; the gate counts that as "not run".

## Left to the builder

Names and layout of the restored scripts; how the stub manifest names packages; whether `faults.py` becomes
`faults.py` again or stays `rust_text.py` plus a new module; the limits' final numbers.

## Risks

- A faulted `bazel test` under a cold cache may be far slower than Cargo's incremental build. The deadline then cuts the
  proof short and the gate fails closed ("faults left out"), which is safe but may make the flow unusable.
- cargo-mutants lists faults Bazel cannot build (a crate the stub names wrongly): they are dropped as "no compile" and
  counted; a plan whose faults are all dropped fails.
