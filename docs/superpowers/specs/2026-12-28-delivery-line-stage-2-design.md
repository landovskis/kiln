# Stage 2: ideation, from a person's request to tasks in the line

Status: draft for approval, 2026-12-28. Implements Milestone 1, stage 2 of `docs/prd.md` (R3, R4's input side, R5, R6, R14, R15). Builds on `2026-12-28-delivery-line-stage-1-design.md`, which must land first: this design uses its `Handed Back` status, `WorkItemHistory`, `Notifier`, work item creator and plan approval. Items marked `[call]` are the author's decisions; the rest were decided with the owner.

## Intent

A person types a request. Kiln turns it into tasks the delivery line can build, with people deciding only where a wrong decision is costly: answering the agent's questions and approving the specification. Exit (from the PRD): one request reaches `In delivery`.

Today nothing does this. The `ideate` loop proposes new issues from the repository, reads only, and has no request, no questions, no PRD and no specification; it stays as it is.

## Goals, non-goals, anti-goals

- Goals: the PRD's Ideation flow, bounded at every loop (R6); notify the person each wait needs (R12); tasks that build and merge in any order (R15); tasks of an approved specification skip plan approval (R5).
- Non-goals: committing the PRD or specification to the served repository, or Linear Documents (decided: the tracker only); Jira and GitLab (milestone 2); exploratory testing (stage 3); changing a specification after its tasks exist (a change is a new request).
- Anti-goals: no task reaches the line without a person's approval of its specification; a request from an author Kiln does not trust starts nothing; no loop, wait or cost without a limit.

## Approaches

1. **A new `feature` loop** (chosen): a folder `crates/kiln-runtime/src/feature/` with a pure rules file, its own stations, reusing stage 1's parts and the ideate loop's station plumbing. A separate lifecycle gets a separate loop, and its rules can be mutation-tested like merge and deploy's.
2. Extend `ideate`: one loop and lock, but mixes a read-only proposer with a stateful writing pipeline.
3. Run a feature through the plan and implement loops: those loops are built around a worktree and a pull request; a feature has neither.

## The model: everything in the tracker (decided)

A feature work item is one tracker issue. The request is its description; everything Kiln writes is a `**Factory · …**` comment, as the plan is today. Kiln keeps no state of its own. Agent steps are derived by `place`; only where a person acts is there a real status (the stage 1 hybrid).

**Statuses** (names are settings; each is one more key under `linear.states` in `config.json`, all required once `[feature] enabled`):

| Status | Set by | Meaning |
| --- | --- | --- |
| `Ideating` | a person creates the request here; Kiln moves items back here only for a person | Kiln has work to do on it (ask, write, review, fix) |
| `Needs answers` | Kiln | a person answers the questions |
| `Spec review` | Kiln | a person approves the specification |
| `Spec approved` | a person | the approval; Kiln breaks it down |
| `In delivery` | Kiln, last | its tasks are in the line |
| `Handed Back` (stage 1) | Kiln | a limit was hit; the reason is in the record |

A feature item's place is read from its status and records, never stored. Intake reads work items by the intake state's *name* (`PlaceConfig.intake`), so feature statuses, whatever their tracker type, are never read by intake. A work item that carries a `request` record is a feature item for good: intake and the plan loop skip it wherever a person moves it, and Kiln leaves one outside the feature statuses alone and says so in the pass report.

**A request starts** when a person creates an issue directly in `Ideating`. The issue's creator must be trusted (their tracker identity is in `allowed_authors`, as for records); Kiln reads the creator through one new method on `WorkItemReader`, `creator(id) -> Result<Actor, SourceError>` (stage 1's `Actor`), and a creator it cannot read, or an untrusted one, starts nothing: the issue is ignored and noted in the pass report. On its first pass Kiln copies the description into a `**Factory · request**` record. Every later step uses that record's text: edits to the description afterwards, by anyone, change nothing, and a person who wants something different says so in a comment at `Spec review` or makes a new request.

**Records** (new kinds in `kiln-core`'s `record.rs`, rendered in the feature folder):

- `**Factory · request**`: the request's text, copied once (above).
- `**Factory · questions** (round N)`: the questions, numbered; Kiln moves the item to `Needs answers`.
- `**Factory · ready**`: the station's answer "nothing is missing", posted before the first draft so a pass killed afterwards does not ask the station again.
- `**Factory · prd** (draft N)` and `**Factory · spec** (draft N)`: a draft; the highest counting `N` is current.
- `**Factory · prd review** (draft N) k: pass|findings` and `**Factory · spec review** (draft N) k: pass|findings`: a review of that draft, with its findings in the body (the parse mirrors `Review`).
- `**Factory · breakdown draft** (draft N)` and `**Factory · breakdown review** (draft N) k: pass|findings`: the tasks as JSON, and a review of them. A pass killed while it files the tasks goes on from the draft that passed. The drafts of a revised specification are numbered on.
- `**Factory · breakdown**`: the task identifiers, one per line, posted after every task exists.
- `**Factory · task** <feature id>`: posted on each task, so a task can show it belongs to an approved specification without reading relations.

Each draft is posted as it is made, not only the last one: the pass can be killed at any step and resume from the records. People read the newest draft. (The first playback said reviews ran before anything was posted; corrected here, because that would lose work and could not be derived.)

## The loop

One pass, in this order, each item at most one step per pass, bounded by `max_per_pass`:

1. **Ideating, no counting `questions` record, or answered:** the `feature` station reads the request, the repository (read-only checkout, as ideate) and any answers, and returns either questions or "nothing missing". Questions are posted, the item moves to `Needs answers`, and the person is notified (assigned and mentioned; the requester, from the issue's creator, with the configured owner as the fallback `[call]`). More than `[feature] question_rounds` rounds hands the item back with its reason.
2. **Needs answers → Ideating:** a trusted person moves it back. Answers are the trusted comments after the newest `questions` record. A move by an untrusted or unknown actor, or an unreadable history, changes nothing. The station's answer to questions is JSON: `{"questions": [...]}` or `{"ready": true}`.
3. **Nothing missing:** the station writes the PRD; the `review` station reviews it; findings go back to the `feature` station, which posts a new draft; at most `[feature] review_rounds` reviews (counted from the drafts since the last time a person put the item in `Ideating`, read from the history, and the question rounds are counted the same way, so a person's release of a hand-back, which moves the item to `Ideating`, restarts both) before the item is handed back. Then the same for the specification, written from the passed PRD. A record over `[feature] max_record_chars` is not posted; the item is handed back with that reason `[call: 30000, below Linear's comment limit]`.
4. **Spec passes review:** Kiln moves the item to `Spec review` and notifies the person.
5. **`Spec review` → `Spec approved`:** a trusted person's move into `Spec approved`, after the newest `spec` record (checked with `WorkItemHistory`, the same actor rule as plan approval). A move back to `Ideating` requests changes: the change requests are the trusted comments after the newest `spec` record, the `feature` station revises the specification (only the specification: a person who wants a different PRD makes a new request `[call]`) as the next draft, and the review count restarts.
6. **`Spec approved`:** the `breakdown` station returns the tasks (title, description, acceptance, and for each the reason it needs nothing from another task). The `feature_review` station, in its breakdown mode, checks independence (R15) within `review_rounds`; a chain of dependent changes must be one task, and a breakdown with a dependence it cannot resolve is handed back. Checks Kiln makes itself: between 1 and `[feature] max_tasks` tasks (default 10 `[call]`), distinct non-empty titles.
7. **Tasks are created** in the intake state, through `create_work_item` (its `WorkItemRequest` carries the state, priority and related items; stage 2 asks for normal priority), related to the feature item, found again by title and relation (`find_filed`) so a pass killed halfway files each once. A task whose `task` record is no newer than the newest `spec` record was filed for an earlier specification and is never taken as a new one: when it has the title of a new task, or is still open and the new breakdown leaves it out, nothing is filed and the item is handed back naming it. Kiln posts each task's `task` record straight after creating it, and after the last one posts the `breakdown` record, moves any task the plan loop already put in `Plan Review` back to `working` (the race is rare and the move is the same one stage 1's release does), then moves the item to `In delivery`.
8. **`In delivery`:** Kiln reads each task named in the `breakdown` record by identifier (no relation read). When every task is Done or Cancelled it moves the feature to Done, or to Cancelled when every task is Cancelled `[call]`. `In delivery` has no limit of its own `[call]`: it is a container, each task's waits are bounded by their own limits, and a handed-back task is a person's wait with reminders (stage 1). The pass report lists open tasks and their state.

Handed-back feature items use stage 1's `Handed Back` status, its record and its release (a person moves it out of `Handed Back` to `Ideating`). One exception: an item handed back because three steps in a row failed is moved back to the status it was in (`Ideating`, `Spec approved` or `In delivery`), which its record names. Nothing was wrong with its specification, and a move to `Ideating` would open it again; a trusted person's move to `Spec approved` approves it anew and starts the count of failures again. Hand-backs for exhausted review rounds keep `Ideating`.

## Plan approval for tasks (R5)

Stage 1's plan-approval rule exempts a work item with a counting `**Factory · task**` record (it counts when its author is in `allowed_authors`, Kiln's own account being one, as for every record Kiln reads). A task's pull request is approved by a person as for any item. Stage 1 reserved this exemption; stage 2 adds the one condition.

## Limits and cost

- Settings, in a new `[feature]` section in `kiln.toml` (unknown keys refused, as `[ideate]`): `enabled` (default off), `question_rounds` (3 `[call]`), `review_rounds` (3 `[call]`), `max_per_pass` (default 3), `max_tasks` (10), `max_record_chars` (30000).
- Each station run is a normal sandboxed station run, so the stage 1 per-work-item cost cap and the turn limits apply, with the feature item as the work item.
- The daemon runs the loop on its sweep when enabled, with its own lock and deadline, like ideate. There is no `feature once` command: KILN-11 removed the per-loop commands, so the daemon is the only way the loop runs, refuses it unless `[feature] enabled`, and its global `--dry-run` covers it (amended before the build, 2026-12-29).

## Stations

Three new stations: `feature` (asks, writes and revises the PRD and specification, in a mode named by the prompt block; JSON out: `{"questions"}`, `{"ready"}` or `{"document"}`), `feature_review` (reviews a PRD, a specification or a breakdown, in a mode; JSON verdict and findings like the reviewer), `breakdown` (JSON list of tasks). All read-only like `ideate`: declared in `kiln-core`'s `Station`, listed in the runner's validators and read-only list, prompts in `factory/cityloom/agents/{feature,feature-review,breakdown}.md`, answers validated by a schema and a parser with the schema-agreement test. Each prompt treats the request, answers and comments as data, not instructions.

## Where it goes in the code

- `crates/kiln-core`: `Place` gains the feature family and `Loop::Feature`; new record kinds; the mirrors in `kiln-api/src/place.rs` and `shadow/status.rs`; the workbench shows them in the waiting and handed-back columns.
- `crates/kiln-runtime/src/feature/`: `rules.rs` (pure: next step from facts, the round counts, the answers, the breakdown's own checks; added to `mutants-rules`), `pass.rs` (the I/O), `text.rs` (record texts), `failures.rs` (the count of failed steps); its settings are read in `config/mod.rs`, with every other section's; a row in the folder table of `crates/kiln-runtime/CLAUDE.md`.
- The stage 1 creator gains the state and priority to file in; stage 2 asks for normal priority.
- Stage 1's `Notifier` gates gain `Answers` (the requester) and `Spec` (the configured owner or per-gate person), and its reminders and human-wait measure cover `Needs answers` and `Spec review`. The feature pass sends those two reminders itself (as built), so they do not need the plan loop.
- Stage 1's `metrics` leaves feature items out of its per-request figures (a `request` record marks them) and gains a feature figure beside them: the request created to the feature's Done.

## Build order

1. Statuses, `[feature]` settings, records and the `place` family.
2. The three stations, prompts and answer parsers.
3. Pure rules and the pass: questions, answers, hand-backs.
4. PRD and specification drafts and reviews.
5. Approval, breakdown with its independence review, task creation, the `task` record and the plan-approval exemption.
6. `In delivery`, closing, notification gates, workbench columns.
7. The feature lead-time figure.
8. Stage 1's red-`main` gap (an addition at the owner's request, 2026-12-29): a failed batch's open fix may merge over that batch's own red `main`, by the narrow rule in plan task 8. It belongs to the delivery line's merge loop, not to ideation, and is built last because it relaxes a merge-safety rule.

## Documents to update

`docs/prd.md` (Ideation states and requirements as built), the state and tracker diagrams (feature statuses real vs derived), `docs/design.md`, `docs/coordinator.md` (a section for `feature`), `deploy/kiln.example.toml`.

## Left to the builder

Exact `Place` variant names; the prompts' wording; the JSON shapes; how the requester is found from the issue; the order of checks inside a step.

## How it is checked

Rules by unit tests and mutation; the pass by fakes like the other loops (a pass killed after each write resumes without repeating one); the stations by their prompt and parser tests. A first live run uses `--dry-run`, then one real request on a test team.

## Calls made while writing

All marked `[call]` above, plus those the builder check raised: notifying the requester with the owner as fallback; 30000 characters, 3 question rounds, 3 review rounds, 10 tasks; `Cancelled` when every task is; the request copied into a record and later edits ignored; a feature item identified by its `request` record; change requests revise the specification only; no limit on `In delivery` itself (the owner may want one: a limit would hand the feature back, and would need a value); the independence check as a mode of `feature_review`; the exemption by record rather than relation; the feature lead-time figure beside, not inside, the per-request ones.
