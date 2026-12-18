# The GUI around tasks, gates, guards and runs

Date: 2026-12-18. Status: built. The tone and phase classes (`chip ok|wait|stop`, `phase past|here|ahead`) have no rules yet in the
design system's Kiln stylesheet: the words carry the meaning, and the issue's current phase is also strong and `aria-current`. Follows `2026-12-17-tasks-gates-guards-design.md`.

## Intent

The GUI shows the line as the coordinator's old loops saw it: a project's issues in columns (triage, implement, review,
merge, handed back, done) and, per issue, its places, station attempts and deploy actions. The model is now phases, each
worked by its loop, and runs: a loop run with its tasks, their rounds, gate checks and guard verdicts, recorded in
`loop_runs`, `task_runs`, `task_rounds`, `gate_runs` and `guard_runs`. The GUI is redesigned to show that model.

## What changes

- **Pipeline** (was Line, `#/pipeline/<project>`; `#/line/...` links still open it). A project's issues in its phases'
  columns: **Intake**, **Build**, **Merge**, **Deploy**, then **Handed back**, **Done** and **Other**. Each phase column
  names its loop and its latest recorded run (how it ended, when, a link to it). Each card shows how the issue's latest run
  ended, beside its place and owner. The place-to-phase mapping is `PlaceName::column` in `kiln-api`: triage and plan are
  intake; the worktree, the build, the review, the evidence and the PR's preparation are build; a PR in review is merge; a
  merge whose deploy is watched is deploy (it was done).
- **Issue** (`#/issue/<key>`). A strip of the phases with the issue's current one marked, then its runs, newest first, each
  a line that links to the run; then, as before, its places (now with their phase), attempts and deploy actions.
- **Run** (new, `#/run/<id>`). One loop run: its phase, its item (a link to the issue), when, and how it ended; then its
  tasks in order, each with its runs (round, outcome, detail), its gate checks (round, gate, result, why) and its guards'
  verdicts (round, guard, verdict, why).
- **Owners** are worded by phase: the implement loop is the *build* loop.
- Overview, Morning, Attention and Health are unchanged.

## Wire types (`kiln-api`)

- `Column`: `Intake`, `Build`, `Merge`, `Deploy`, `HandedBack`, `Done`, `Other`.
- `Pipeline { fresh, project, columns: Vec<PipelineColumn> }`, `PipelineColumn { column, last_run: Option<RunSummary>,
  cards }`; `IssueCard` gains `last_run: Option<RunSummary>`. `GET /api/pipeline/{project}` replaces `/api/line/{project}`.
- `RunSummary { id, phase, item, at, end: RunEnd }`, `RunEnd` one of `Finished`, `Blocked { task, gate, check, why }`,
  `Failed { task, why }`, `Refused { task, guard, why }`, `Stopped { phrase, why }`, `Unknown(String)` (stored text this
  build does not know). `CheckKind`: `Passed`, `NotPassed`, `Running`, `HandBack`, `Unknown(String)`.
- `Run { fresh, summary, project, tasks: Vec<TaskRunView> }`, `TaskRunView { task, rounds, checks, guards }`.
  `GET /api/run/{id}`; 404 for an id not stored or of another repository.
- `Issue` gains `runs: Vec<RunSummary>`.

The reader treats a store without the run tables as one with no runs.

## Not in this change

The products and their flows: the store keeps no flow per issue yet (triage's record names it, in Linear), so the pipeline
is one per project, with the four phases every flow has. A flow per issue, and a pipeline per flow, wait for the store to
keep it.
