# Concepts

## The factory and the served repository

The **software factory** is a line of agents that serves a repository, the **served repository**. The factory's own
settings and gate scripts are in the **factory folder** (`factory_dir`), and the station prompts all products share in
`agents_dir`, where a repository's factory folder can replace any of them. Both are outside every checkout,
so that nothing a branch holds can change what Kiln reads or runs. This repository carries CityLoom's in
`crates/kiln-runtime/factory/cityloom/`, and the shared prompts in `crates/kiln-runtime/factory/agents/`.

The **tracker** holds the work; a **work item** is one unit of it (an issue, a ticket). The **code host** holds the
repositories, pull requests, reviews, checks and CI runs.

A **product** is a team in the tracker and the repositories it ships from. The first repository listed is the product's
**primary**. See [Products and repositories](../guide/products.md).

## Flows, phases and loops

A work item's **flow** is chosen by its triage: `code` (a change to the product's code), `docs` or `tests` (which is
[off](../guide/loops/intake.md#the-tests-flow-is-off)).

A flow is a pipeline of **phases**, and each phase has a **loop**. One pass of a loop works every work item in its phase.

| Loop | What a live pass does |
| --- | --- |
| [Intake](../guide/loops/intake.md) | Triages new work items: feasible, or handed back with the reason. |
| [Plan](../guide/loops/plan.md) | Plans the feasible ones; releases hand-backs a person resolved; sends reminders. |
| [Implement](../guide/loops/implement.md) | Tests, code, review, evidence, walkthrough and pull request. |
| [Merge](../guide/loops/merge.md) | Merges the pull requests a person approved, as one batch. No model is involved. |
| [Deploy](../guide/loops/deploy.md) | Waits for the deploy, probes the site, closes the work items. |
| [Ideate](../guide/loops/ideate.md) | Proposes new work items into a state no other loop reads. |
| [Feature](../guide/loops/feature.md) | Turns a person's request into questions, a PRD, a specification to approve, and tasks for the other loops. |
| [Explore](../guide/loops/explore.md) | Tries a build of `main` the way a user would, and files the bugs it can show twice in `Bug review` for a person to judge. |

## Stations, gates and guards

A **station** is one agent's job, such as the planner or the reviewer. It runs as `claude -p` inside a sandbox.

| Station | Key in `[runner.stations.*]` |
| --- | --- |
| Triage | `triage` |
| Planner | `planner` |
| Test writer | `test_writer` |
| Implementer | `implement` |
| Writer (docs) | `writer` |
| Reviewer | `reviewer` |
| Evidence capture | `capture` |
| Evidence check | `evidence_check` |
| Merge | `merge` |
| Product owner | `product_owner` |
| Ideate | `ideate` |
| Walkthrough | `walkthrough` |
| Feature (questions, PRD, specification) | `feature` |
| Feature review | `feature_review` |
| Breakdown into tasks | `breakdown` |
| Exploratory testing | `explore` |
| Duplicate bug check | `dedupe` |

A loop is an ordered list of **tasks**. A task is done when its **gates** pass. A gate is never a model: it reads facts (a
record, a pull request's state, a branch) or runs a fixed program such as `gate.py green`. A task run by a station also
has **guards**: a *before* guard limits what the station may do, and an *after* guard judges what it produced. Only output
that every after guard allows leaves the sandbox.

For the code flow, the **red gate** proves the new tests fail before the code exists, and the **green gate** proves they
pass after.

## Records and where a work item is

Kiln writes what happened as comments on the work item, each headed `**Factory · <record>**`. They are the contract between
Kiln, the older Claude Code skills and the person. Only comments by an author in `allowed_authors` count.

Where a work item is follows from its tracker state, labels, records, worktree and pull request. The pure function
`kiln_core::place` computes it, so deleting Kiln's database changes no placement. (It does lose which projects are
[paused](../guide/workbench.md#pausing-a-project).)

## Where a person comes in

A tracker status exists only where a person acts: the intake state, `Plan Review`, `In Review`, `Handed Back`, Done and
Cancelled. A feature request is the exception: its [five statuses](../guide/loops/feature.md) also show Kiln's turn. A **hand-back** is the factory's safety valve: when it cannot go on safely, it says why and waits. A **stop**
is the merge loop's: no batch merges until a person clears it. See [The delivery line](../guide/delivery-line.md).
