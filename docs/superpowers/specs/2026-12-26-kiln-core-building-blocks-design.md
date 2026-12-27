# kiln-core holds the loop building blocks: design

Date: 2026-12-26. Status: draft, waiting for the owner's approval of the whole document.

Changes what `docs/design.md` says kiln-core is for. Builds on `2026-12-17-tasks-gates-guards-design.md`.

## Intent

The owner's words: kiln-core should provide the traits for kiln-runtime to implement; the loop building blocks should
be there, but not the specific loops. So kiln-core becomes what any loop is built from, and everything that belongs to
one of the factory's loops lives in `kiln-runtime`.

## Goals

- kiln-core holds the runner (`Loop`, `Task`, `Gate`, `AgentTask`, `Guard`), the run records, the interfaces to the
  outside world, and what every loop shares.
- The rules of the intake, plan, implement, merge, deploy and ideate loops are in `kiln-runtime`, each in the folder of
  the loop that owns it.
- The types that loops duplicate today are in kiln-core once.

## Non-goals

- Moving the passes onto the `Loop` runner. The 2026-12-17 design already plans that, loop by loop.
- Changing what any loop does, reads, writes or posts.
- Moving the many traits of `kiln-runtime` that one loop alone uses.

## Anti-goals (failures even if it "works")

- A gate, a guard or an import check becomes weaker, or one of its tests is dropped, in the move.
- kiln-core gains I/O.

## Constraints

- One branch for the whole move (the owner's choice). Each commit builds and passes its tests.
- `just check` passes, with warnings as errors.
- `kiln-api` is compiled to WebAssembly and uses `kiln_core::place`, so `place` and what it needs stay in kiln-core.
- `kiln-runtime` is a binary with no library. A `pub` item that only tests use is reported as dead code there, and
  integration tests cannot reach its modules.
- `origin/main` has moved since this branch was made (the Sonar change in the merge loop). Rebase before the first move,
  and again before the pull request.

## Approaches

For where the loop logic goes, the owner first chose to move it into kiln-core, then replaced that with the split above,
and chose to move the loop rules already in kiln-core out to `kiln-runtime`. For how to make the move:

1. **Loop by loop.** Building blocks first, then one loop's rules at a time, each step merged on its own. Small reviews;
   core is half-moved until the last step. This was the recommendation.
2. **One sweep.** The same layout on one branch. No half-moved state on `main`; a large review that is likely to conflict
   with other work. **Chosen by the owner.**
3. **A `kiln-runtime/src/rules/` folder.** The most mechanical, and keeps pure code visibly apart, but each loop's code
   stays split across two places.

## What stays in kiln-core

`activity`, `agent`, `approval`, `claude`, `code_host`, `facts`, `hooks`, `hooks_map`, `place`, `provider`, `record`,
`run`, `sandbox`, `secret_scan`, `task`, `tracker`, `trust`, `wake`, and the new `station` and `faults`.

Two types move within kiln-core, because a staying interface needs them and their module leaves:

| Type | From | To |
| --- | --- | --- |
| `Candidate`, with any type it is made of | `queue` | `tracker` |
| `CheckLine` | `gates` | `code_host` |

## What moves to kiln-runtime

| kiln-core module | New home under `kiln-runtime/src/` |
| --- | --- |
| `triage`, `intake_text`, `plan_check`, `plan_repo` | `intake/` |
| `queue` (rules) | `intake/queue_rules.rs` |
| `ideate` | `ideate/proposals.rs` |
| `implement` | `implement/rules.rs` |
| `implement_answers`, `implement_text` | `implement/answers.rs`, `implement/text.rs` |
| `code_answers`, `accept`, `accept_record`, `accept_verdict` | `implement/` |
| `import_check`, `import_rules`, `rust_text`, `pr_text` | `implement/` |
| `merge_plan`, `gates`, `ci` | `merge/plan.rs`, `merge/gates.rs`, `merge/ci.rs` |
| `deploy` | `deploy/rules.rs` |

A rule used by several loops goes to the folder in the table; the others import it from there, as
`crates/kiln-runtime/CLAUDE.md` allows.

Moved code takes its tests with it. Fixtures that only moved tests read go to `crates/kiln-runtime/tests/fixtures/`.
The `import_check` properties in `kiln-core/tests/properties.rs` become property tests inside `kiln-runtime`; the
`activity` and `redact` properties stay. Dependencies follow the code: each is added to `kiln-runtime` if a moved module
needs it, and removed from kiln-core if nothing left there does.

## New building blocks

The test for a building block: at least two loops use it.

- **`Stop`.** `intake::pass::Stop` is deleted; every user takes `kiln_core::task::Stop`, which has the same fields.
- **A station's reply.** `intake::pass::Ran<T>` (three variants) and `implement::pass::Ran<T>` (five) become one
  `kiln_core::station::Reply<T>` with `Done`, `Bad`, `Failed`, `Wasted` and `Stop`, documented as the implement loop's
  variants are today. The new name keeps it apart from `task::Ran`. Intake, plan and ideate never produce `Bad` or
  `Wasted`; where they match, both are treated as `Failed`.
- **Saving a loop's run.** A `RunRecorder` trait in `kiln_core::run` with `record_run(repo, phase, at, &RunView)`,
  implemented by `Store`. `main.rs`'s `PassLog` keeps its other two methods and requires it.
- **`FaultsCheck`**, with `FaultsOutcome`, moves to a new `kiln_core::faults`. The intake or plan loop and the implement
  loop both use it. `GateFaults`, which runs `gate.py`, stays in `gates/faults.rs`.
- **`StaleInfra`**, with `Swept`, moves to `kiln_core::sandbox`. Intake's triage command and the implement loop both use
  it. `DockerStale` stays in `sandbox/stale.rs`. Both traits keep their signatures. The owner chose to move both.

Checked and left in `kiln-runtime`, although an earlier message in the conversation proposed them:

- background steps, the heavy-step limit and `Gates`: only the implement loop runs them. `merge/real.rs` uses `Gates`
  too, but that is the merge station the implement loop runs, not the merge loop;
- `Shell`, `GhRunner` and `CommandRunner`: shared, but they are how an adapter runs a process, not something a loop asks
  of the outside world;
- the clock: only the daemon uses it;
- the pass locks: passes do not take them through an interface, the wiring around them does.

## Documents to update

`docs/design.md` (the crate table, and every statement that a rule lives in kiln-core), the root `CLAUDE.md` (the crate
line), `crates/kiln-runtime/CLAUDE.md` (the folder table), and a note in the 2026-12-17 design that pure gates now live
beside their loop. Doc comments that name a moved path are updated with it.

## Left to the builder

- The order of the moves, and file names where the table gives only a folder.
- How to treat an item that becomes dead code in the binary: delete it if only its own test used it and it guards
  nothing, otherwise mark it `#[cfg(test)]`. List each one in the pull request.

## How it is checked

- `just check` passes.
- The number of tests run does not drop, apart from those of items deleted as dead code.
- The new types get a failing test first where they have behaviour (`RunRecorder` on `Store`).
- kiln-core's manifest and source show no new I/O.
