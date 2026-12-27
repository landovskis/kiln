# Flows, phases and loops: tasks, gates and guards

Date: 2026-12-17. Status: approved; steps 1 and 2 built, step 3 in part, runs recorded. The optional plan phase (step 6a) was added on
2026-12-18; its own loop, switch and command are built, the rest of the step is not.

## Intent

Give the factory one shape at every level: products, and each product's repositories, are worked in parallel; a product's
issues go through flows; a flow is a pipeline of phases, each phase has its own loop, a loop is a list of
tasks run in order, each blocked by gates, and a task run by an agent also has guards. Today the loops are shared by every
flow and branch on the flow inside; each loop has its own shape; and what says a task is done, or what an agent may do, is
spread through its pass's code.

## Terms

- **Product**: a `[[products]]` entry of `kiln.toml`: a Linear team and its GitHub repositories (`[[products.repos]]`, the
  first the primary). Products, and the repositories of each, are worked in parallel.
- **Flow**: the path an issue takes, chosen by its triage: the **implement** flow (a change to the product's code; today's
  `Flow::Code`), the **docs** flow, the **tests** flow, and a new **CI** flow (a change to CI configuration only). A flow is a
  pipeline of phases.
- **Phase**: one stage of a flow's pipeline: **intake**, **plan**, **build**, **merge**, **deploy**. An issue is in one phase
  at a time, and moves to the next when its phase is done. Each phase has its own loop. *Build* is today's implement loop's
  work; it is renamed so that "implement" names only the flow. *Plan* is the one **optional** phase: a flow's pipeline may
  leave it out (see **The plan phase**). The plan loop already runs apart from intake, with its own switch and command (`[plan] enabled`, `kiln plan once`).
- **Loop**: what works a phase. One pass of it takes the issues in its phase and runs its tasks on each; it also decides which
  issues it takes, how many and when it stops (see **Not gates**).
- **Task**: one unit of a loop's work, such as *write the failing tests*, *push the branch* or *post the deployed record*.
  A loop's tasks run in order.
- **Gate**: a check that a task's work is done. It is never run by a model: it reads facts (a record, a PR's state, a
  branch) or runs a fixed program (`gate.py red`, `just test`) and says passed or not. A task is done when its gates pass,
  and the next task is blocked until they do.
- **Agent task**: a task done by a model station (triage, planner, test-writer, implement, writer, reviewer, evidence-check,
  merge, product owner, ideate). It is a task: gates say when it is done, like any other.
- **Guard**: a limit on an agent task. A *before* guard limits what the agent may do while it runs; an *after* guard judges
  what it produced, and only output every after guard allows leaves the sandbox.

- **Run**: one execution of one of the above, and what it found: `ProductRun`, `FlowRun`, `PhaseRun`, `LoopRun`, `TaskRun`,
  `GateRun`, `GuardRun`. A run holds a read-only reference to what it runs (a `TaskRun` to its `Task`) and the state of that
  execution; what it runs holds no state.

A task does the work; its gates check it is done; an agent task's guards limit how the agent does it.

A model's judgement is never a gate. The reviewer, the evidence check and the product owner are agent tasks; what they
decide is posted as a record, and a gate checks the record (for example, a passing review at the head).

Names in the repository Kiln serves: `gate.py red|green|docs|tests` and `gate.py faults` are gates in this sense, as the
factory already calls them. CityLoom's guards (`dependency_guard.rs`, `i18n_guard.rs`, `ui_guard.rs`, the factory's
`guard.py` hook) are CityLoom's tests and hooks, not Kiln guards; the first three are run by gates. Kiln's documentation
says "Kiln guard" where it could be read either way.

## Goals

- Products and repositories are worked in parallel: one repository's slow pass, stop or failure does not hold up another's,
  in the same product or another.
- Every flow is a declared pipeline of phases, and every phase's loop a declared, ordered list of tasks; neither needs its
  pass read to be understood.
- Where an issue is follows from the pipeline: its phase is the first one whose tasks are not all done.
- A pass that stops says which task stopped and which gate or guard stopped it, as data, not only as text.
- A task is done exactly when its gates pass: the same check says a pass may skip it and that a run of it succeeded.
- An agent task cannot skip a guard: the run that checks them is written once, for every agent task.
- No gate is a model's call.
- The same tests pass before and after each loop is moved.

## Non-goals

- Moving a loop onto the runner changes no behaviour: what it reads, writes and decides stays the same, and its tests pass
  unchanged (steps 1 to 6 of **Order and checks**).
- The changes of behaviour are only those this note names, each a step of its own with its own tests: a batch per flow, the
  blockers (merge and deploy wait; a cancelled blocker hands back), products and repositories in parallel, and the CI flow.
- No change to the records Kiln posts (`**Factory · …**`), which the skills and the other loops read; hand-backs use today's
  form (a label and a comment). The CI flow's `Flow: ci` is the one addition, outside Kiln first (step 10).
- No change to the sandbox, the stations' prompts or `gate.py`.
- No new store table in the first step (see **Recording**).
- No change to what the daemon's queue of wake-ups, its sweep and its webhooks do: their key becomes the phase instead of
  `LoopKind` (step 6), and its workers change only for step 9.

## What exists today

| Loop | Closest thing to tasks | Closest thing to gates (checks that work is done) | Shape |
| --- | --- | --- | --- |
| Implement | `implement::Step` (`CreateWorkspace`, `RedBuild`, `GreenGate`, `Review`, `Evidence`, `Prepare`, …) | `gate.py red`, `green`, `docs`, `tests`; the records at the head that `place()` and `next_step()` read (red, green, review, PR, accepted); the PR's CI, Sonar and `CLEAN` | Picks one step from the facts, acts, reads again |
| Deploy | `deploy::pass::Action` (`PostDeployed`, `Finish`, `HandBack`, `Wait`), each a list of named steps (`run_steps`) | `judge()` (the deploy run went through), the live-site check, the `deployed` record, the issue's state | Plan, then apply |
| Merge | Sections 1 to 6 of `merge/pass.rs` and steps 1 to 9 of `merge/integrate.rs`, in comments | `approval()` (a person approved this head), `just test` on the integration branch, the integration PR's checks, the `merged` records (`missing_records()`) | One long sequence |
| Intake | `triage_issue`, `plan_issue` | a counting feasible record and label; the plan's checks and `gate.py faults`; a counting plan record | Procedural |
| Ideate | the station, then the creation of issues | `select()` (no repeated title), the issues in `Proposed` | Procedural |

The agent tasks' guards exist too, in the sandbox runner, the import and the passes:

| Guard | When | Today |
| --- | --- | --- |
| Tools and commands the station may not use | before | `sandbox/claude_cmd.rs` (`--disallowedTools` for read-only, writing and product-owner stations) |
| Model, memory, time limit | before | `[runner.stations.<station>]` |
| Comments shown only from `allowed_authors` | before | what goes into the prompt |
| Only the test-writer writes test files | after | `import_check::TEST_FILES`, the import's path barrier |
| The red commit's shape (tests, `todo!()` stubs, trailer) | after | `check_red_commits`, `is_stub_diff`, `is_red_change` |
| What the implementer may add beside code | after | `check_green_extras`, `is_guard_table_additions`, `is_fluent_additions`, `is_json_additions` |
| The bundle's size | after | `[implement] max_import_bytes` (`sandbox/runner.rs`) |
| No credential in the output | after | `sandbox/runner_scan.rs` (token values and their reversed, hex and base64 forms) |
| The answer fits its schema | after | `claude --json-schema` and the validators; a bad answer is asked again once (`is_bad_answer`) |

### Not gates

The passes also check things that say whether a task may run *now*, not whether work is done. They are not gates. With a
loop per phase they belong to the phase's loop, which decides which issues it takes, how many, and when it stops:

- the heavy-step limit (`heavy_limit`) and a gate or capture still running;
- the queue's room (`caps_in_flight`, `caps_awaiting_approval`, `max_open`) and `--max`;
- a label that waits for a person, an open merge stop, a paused project;
- rounds left (`rounds.*`, `implement_rounds`);
- an open Linear blocker: the intake's queue skips the issue today, and the merge and deploy phases wait for it too (see
  **Blockers**);
- Claude signed out or its limit reached.

## Flows and phases

![The pipelines](2026-12-17-tasks-gates-guards/pipelines.svg)

Today four loops (intake, implement, merge, deploy) are shared by every flow. The flow is read inside them: `place()` and
`next_step()` branch on `Flow::Code`, `Docs` and `Tests`, and the implement pass runs three sets of steps. In this design each
flow is a pipeline of its own, and each phase of it has its own loop:

| Flow | Intake | Plan (optional) | Build | Merge | Deploy |
| --- | --- | --- | --- | --- | --- |
| Implement | triage | plan | workspace, failing tests (`gate.py red`), implement (`gate.py green`), push, review, evidence, PR, prepare, accept, move to review | batch, test, integration PR, CI, merge, post merged | wait for the deploy, post deployed, close, remove the worktree |
| Docs | triage | plan | workspace, write the pages (`gate.py docs`), push, review, evidence, PR, prepare, move to review | as implement | as implement |
| Tests | triage | plan (`gate.py faults`) | workspace, write the tests (`gate.py tests`), push, review, evidence, PR, prepare, move to review | as implement | as implement |
| CI | triage | plan, or none (the CI flow's note decides) | workspace, change the CI configuration (`just test-scripts`, `just format-check`), push, review, PR, prepare, move to review | as implement | nothing to deploy: post deployed, close, remove the worktree |

Phases with the same tasks in several flows (merge, deploy) can share one loop definition; each flow still has its own phase.

### The plan phase

Planning is a phase of its own, between intake and build: *write the plan* (agent: planner; gates: the plan's checks and,
for the tests flow, `gate.py faults`) and *post the plan* (gate: a counting plan record). It is a pass of its own
(`plan_once`, around `plan_issue`); intake keeps only triage, which is the same in every flow, and the plan phase is the first
phase that belongs to the flow triage chose.

**Optional.** A flow's pipeline either has the plan phase or leaves it out; every other phase is in every pipeline, in the
order intake, plan, build, merge, deploy. The implement, docs and tests flows keep it, because their build phase works from
the plan: the test-writer's tests, the writer's facts and the tests flow's `## Faults`. A flow without it goes from intake
straight to build, and its build phase reads no plan. Whether the CI flow has one is for its own note.

**Passed through.** In a flow that has the phase, a work item whose plan is already there (a counting plan record, such as
one a person in `allowed_authors` posted) finds the phase done when it reaches it, by the rule that a task whose gates pass
is not run: the planner is not asked. This is what an allowed author's plan comment does today.

**Without a plan.** The plan is where two things come from today, and a flow without the phase must get them elsewhere:

- the repository, for a product of several (`Repo: owner/name`): a flow without a plan phase builds in the product's
  primary repository, as an older plan with no line does today;
- the worktree, which the planner's step makes today: the build phase's *workspace* task makes it when it is missing.

**Where it runs.** Like intake, the plan phase reads the whole team and runs once per product, in the primary's clone; it
is where an issue's repository is chosen, so it must run before any repository's loops take the issue.

### A batch per flow

Each flow's merge phase batches only that flow's approved PRs: an implement batch, a docs batch, a tests batch, a CI batch,
each with its own integration branch, integration PR, version commit and merge commit, and so its own deploy. Today one merge
pass puts every approved PR, whatever its flow, in one batch.

What stays shared is `main`: one branch, one Postsubmit run and one deploy at a time. `deploy_clear()` is about `main` (the
newest Postsubmit run went through, and every merged issue is deployed), not about a flow. So the flows' batches are
dispatched **one at a time**: a flow's batch is dispatched only once the deploy before it, of whatever flow, is recorded, as
today. A batch per flow decides what goes in a batch, not how many run at once (see **Open questions**).

What today's merge loop assumes and must change:

- `decide_dispatch()` reads two open integration PRs as an error (`OpenIntegration::Many`). With a batch per flow it reads the
  open integration PR of the flow it is dispatching for; an integration PR names its flow (its branch
  `integration/<flow>-<stamp>`, and a line of its body).
- `missing_records()`, the red hand-backs and the resume of an open batch read the integration PRs of their own flow.
- The store keeps at most one open stop per repository (`merge_stops_one_open_per_repo`). A stop is still the whole repository's
  while batches go one at a time; it would gain a flow only if they ran at once.
- One integration worktree (`[merge] integration_dir`) is enough while batches go one at a time.
- Each batch raises the version once, by the highest level of its PRs. A CI batch's PRs ask for `Release: none`: whether
  CityLoom's version check passes an integration branch with no raise is to be checked before the CI flow (step 10).

The deploy phase is unchanged in shape: it already judges each merge commit on its own, so a batch per flow is a deploy per
flow.

The names in records do not change: a triage record's `Flow: code` names the implement flow, and the factory's skills and
CityLoom's `gate.py` go on reading it.

### The CI flow

An issue that asks only for a change to CityLoom's CI configuration: `CI_CONFIGURATION` in CityLoom's
`scripts/ci/ci_changes.py` (`.github/**`, `scripts/ci/**`, `scripts/include/**`, `scripts/check-version.sh`, `.claude/**`).
It does not exist today: triage can name only code, docs and tests, and the line hands such an issue to a person.

It differs from the others in three ways:

- **Its guard is the reverse of the others'.** Today `.github/**`, `scripts/**` and `.claude/**` are in `import_check::GUARDED`:
  no station may change them, because they hold the checks that judge every change. The CI flow's build agent may change
  *only* those paths (an after guard: every changed path is CI configuration), and nothing of the product.
- **It edits its own judges.** The workflows, the CI selector and the factory's gates are what decide whether a change is
  good, so a CI-flow change is never accepted by the product owner or by any check alone: its PR always waits for a person's
  approval, and the merge loop's rule (a person's approval at the head) already holds this.
- **It needs no release and runs no app.** CityLoom skips the version bump for CI configuration and deploys only when a file
  the site is built from changed, so there is no evidence of a running app, no acceptance, and the deploy phase finds nothing
  to deploy. CityLoom's own CI does not run `just test-scripts`, so the build phase's gate runs it.

**The CI/CD agent.** The CI flow's build phase is done by a station of its own, the CI/CD agent, not by the implement station
under another guard: its work (workflows, the CI selector, images, delivery scripts) is not the product's code, and its prompt
and guards are its own. Like every station it runs in the sandbox, and its prompt is the served repository's
`.claude/agents/ci-cd.md` (Kiln refuses to run the flow without it, as it does for `ideate.md`); `[runner.stations.ci_cd]`
sets its model, memory and time. Its guards:

- *after*: every changed path is CI or delivery configuration (see **Open questions** for where delivery ends), and nothing of
  the product, its tests or its documentation;
- *after*: the production side is untouched: the `Deploy to Railway` job, the `production` environment and the lines that name
  a secret (`secrets.*`, `RAILWAY_TOKEN`) are not changed. CityLoom keeps `RAILWAY_TOKEN` in the upload step's `env` alone,
  because a step can reach the later steps of its job and compiled code can read its build's environment; a change there
  could leak the token, so it is a person's to make;
- *before*: no push, no `gh`, and no network beyond the sandbox's, as for every writing station;
- *after*: the bundle's size, the credential scan and the answer's schema, as for every station.

Its work is reviewed by the reviewer, and its PR always waits for a person's approval.

Adding it needs changes outside Kiln: triage's agent and records must be able to name the flow, CityLoom's factory must know
it, and `.claude/agents/ci-cd.md` must be written. It comes last in the order of work (step 10), with a note of its own.

**Where an issue is.** An issue's phase is the first phase of its flow whose tasks are not all done (their gates do not all
pass); within it, the next task is the first whose gates do not pass. This is what `place()` works out today with its ten
ordered steps, and what the Linear states (intake, working, review, done) stand for. The issue's owner, today's
`Placement.owner`, is the phase it is in; the placement itself is a `FlowRun` (see **Runs**).

**Moving on.** An issue leaves a phase when the last task's gates pass. Each phase's last task moves it on as the factory does
today (the move to working after triage, to review after acceptance, to done after the deploy), so the states other loops and
people read stay the same.

**Before the flow is known.** Triage chooses the flow, so an issue in intake has none yet. Intake's one task, triage, is the
same in every flow; triage's record names the flow, and from then on the issue is in that flow's pipeline, starting at its
plan phase, or at its build phase in a flow without one.

**Ideate** works on no issue's path: it creates issues in `Proposed`. It is a phase of no flow: the product holds it beside
its flows (`Product::ideate`), and it is worked like any other phase, by the loop it holds.

**The phase holds its loop.** A phase holds the loop that works it, and nothing else names a loop. Today two enums name the
loops, linked only by their text: `wake::LoopKind` (`Deploy`, `Merge`, `Intake`, `Implement`, `Ideate`), the daemon's key for
wake-ups, workers, the watchdog, the `wakeups` and `daemon_loops` rows, the webhooks' routes (`hooks_map.rs`) and the command
line; and `place::Loop` (`Intake`, `Implement`, `Merge`, `Deploy`, `None`), an issue's owner. Both go. The daemon's key is the
phase's name, `PhaseName` (`Intake`, `Plan`, `Build`, `Merge`, `Deploy`, `Ideate`), which takes over `LoopKind`'s `name()`,
`parse()` and `is_global()` (intake, plan and ideate run once per product); a worker runs the loop its phase holds. An issue's owner
is `Option<PhaseName>`, `None` where today it is `Loop::None`. The text stored and typed stays readable: `parse()` takes
`implement` for `Build`, so the `wakeups` and `daemon_loops` rows, `[implement]` in `kiln.toml` and `kiln implement once`
keep working (see **Open questions**).

## Products and repositories in parallel

Today Kiln runs one worker per loop kind (`daemon/worker.rs`: "a loop never overlaps itself"), and each pass works through
the paired repositories one after another (`git::repos::each`). Each loop has one lock beside the one database
(`implement.lock`, `deploy.lock`, `merge.lock`, `intake.lock`, `plan.lock`, `ideate.lock`). So different loops run at once, but a loop works
one repository after another, and a long build in one repository holds up every other repository's build phase, in its
product or any other.

In this design the loops of different products, and of different repositories of one product, run at once:

```
Kiln
└── Product (Linear team)                          ← in parallel
    ├── intake, ideate: once per product, in the primary's clone
    └── Repository                                 ← in parallel
        └── Flow (implement, docs, tests, CI)
            └── Phase (build, merge, deploy)        ← its own loop
                └── Task, in order → Gates; agent task → Guards
```

**Where each phase runs.** Intake, plan and ideate read and write the whole Linear team, so they run once per
product, in its primary repository's clone, as today. The plan names the repository an issue is built in (`Repo: owner/name`
for a product of several repositories), and from then on its build, merge and deploy phases are that repository's. An issue is
in one repository; two repositories never work on the same issue.

What is a repository's own:

- its phases, one worker each: the worker, the lock and the `daemon_loops` row are keyed by repository and phase (product and
  phase for intake and ideate), not by phase alone;
- its worktrees and integration worktree: each repository already has its own under `<workspace>/<owner>/<repo>/worktrees`,
  and the default `[merge] integration_dir` is made from the repository's main checkout. An `integration_dir` set in
  `kiln.toml` names one directory for every repository, so it becomes a parent, under which each repository gets its own;
- its batches and deploys: each repository has its own `main`, so the one-batch-at-a-time rule of **A batch per flow** holds per
  repository, and two repositories' batches go out at once;
- its stops: an open merge stop already belongs to one repository (`merge_stops_one_open_per_repo`) and stops only that
  repository's dispatch;
- its rows: the pass tables (`intake_passes`, `implement_passes`, `merge_passes`, `ideate_passes`) have no product or
  repository column today and gain one, so the GUI and the status line can say which a pass was for;
- its caps: the in-flight and awaiting-approval caps (`caps.*`) are read from each repository's `.claude/factory/config.json`
  already.

What a product's repositories share: the Linear team and its issues, the intake and its queue, and the product's paused
projects.

What every product and repository shares, and so must be limited across them:

- **the machine**: the heavy-step limit (`[implement] heavy_limit`, the gate and app sandboxes) counts every repository's steps,
  and is shared fairly, so one repository's queue does not take every slot;
- **the Claude account**: one sign-in and one usage limit. A Claude stop (signed out, limit reached) anywhere stops every
  repository's agent tasks, not only the pass that met it;
- **the services**: the Linear key, `gh` and the GitHub App, and their rate limits;
- **the store**: one SQLite file, written by every worker (the busy timeout of `store::BUSY_TIMEOUT` already makes writers
  wait their turn).

A repository that cannot be worked (its clone fails, its configuration does not load) is skipped with its reason, as today, and
the others go on. A product whose team cannot be read, or whose primary's clone fails, has no intake that pass; its
repositories' build, merge and deploy phases still run, as today.

### Blockers

An issue blocked in Linear (a `blocks` relation pointing at it) waits for its blockers in three phases, so that work that
depends on other work reaches `main` and the live site after it, whichever repository or product each is in:

- **Intake**, as today: the queue skips an issue with an open blocker (`Skip::Blocked`), or one whose blockers cannot all be
  read (`Skip::BlockerUnreadable`).
- **Merge**: an approved PR whose issue has a blocker not yet done is left out of its flow's batch, with the reason
  (`waits for CLM-30`), and goes into a later batch once the blocker is done. A blocker that cannot be read holds the PR, as in
  the queue.
- **Deploy**: Kiln does not start a deploy: CityLoom's Postsubmit deploys when `main` is pushed. So the merge's wait is what
  keeps the deploys in order. The deploy phase also waits in what it writes: it does not post `deployed` or close an issue
  while one of its blockers is not done, so an issue is never shown deployed before the work it needs. This covers a blocker
  added after the merge.

**A cancelled blocker hands the issue back to a person.** A blocker whose Linear state is of the `canceled` type (Canceled,
and Duplicate, which Linear gives the same type) will never be done, so waiting on it would wait for good. In whichever of the
three phases meets it, the loop hands the issue back: the needs-review label and a comment naming the cancelled blocker,
posted once (an issue already handed back for the same blocker is not handed back again, as the intake does for a question
today). The person decides: remove the relation, point it at the issue that replaces the blocker, or cancel the issue too;
once the label is lifted the issue goes on from where it was. Today the queue counts a cancelled blocker as open and skips
the issue on every pass, saying nothing; this replaces that silence with a hand-back.

A blocker is done as the queue counts it today: its Linear state is of the `completed` type. The deploy loop moves an issue to
Done only after its `deployed` record, so a done blocker is a deployed one; a blocker that is merged and waiting for its
deploy is still in review, and is not done. The check is the queue's, read from Linear's `inverseRelations`, so it sees
blockers in any team, and so any product.

The blocker check is not a gate: it says whether the merge or deploy may go on now, not whether the issue's work is done. It is
the merge and deploy loops' (see **Not gates**), and a loop that waits says which blocker it waits for.

## Approaches

1. **Leave the shapes as they are; document each loop.** No code change; the shapes still differ and stay unreadable as data.
2. **A task list per loop as data (an enum of tasks per loop), run by one function per loop.** Readable, but every loop
   writes its own runner, and nothing makes an agent task check its guards.
3. **`Task`, `Gate`, `AgentTask` and `Guard` as traits, one runner for every loop.** **Chosen**: one runner, one place where
   guards are checked, and today's checks plug in as gates.

## The model

![The model](2026-12-17-tasks-gates-guards/model.svg)

```rust
// kiln-core/src/task.rs

/// Checks that a task's work is done. Never a model: it reads facts or runs a fixed program.
pub trait Gate<C> {
    fn name(&self) -> &'static str;
    fn check(&self, cx: &C) -> Check;
}

pub enum Check {
    Passed,
    NotPassed(String),   // the work is not done (or not right): the task runs, or runs again
    Running(String),     // the check is still going (a detached gate.py, CI pending): the next pass reads it
    HandBack(String),    // a person decides
}

pub trait Task<C> {
    fn name(&self) -> &'static str;
    fn gates(&self) -> Vec<&dyn Gate<C>>;     // references, so a task holds its gates as plain fields
    fn max_runs(&self) -> u32 { 2 }           // runs of one pass while its gates say NotPassed
    /// Does the work. `problems` is what the gates said after the last run, for a second round.
    /// An agent task records its guards' verdicts in `guards`; the round is the runner's.
    fn run<'a>(&'a self, cx: &mut C, problems: Option<&str>, guards: &mut GuardLog<'a, '_>) -> Ran;
}

pub enum Ran {
    Ran(String),
    Failed(String),                                // nothing was written
    Refused { guard: &'static str, why: String },  // an agent task's guard refused: nothing imported
    Stop(Stop),                                    // the whole pass ends (signed out, limit reached)
}

/// A loop's context: its facts and its ports.
pub trait Context { fn reread(&mut self) -> Result<(), Stop> { Ok(()) } }   // after a task that ran

// kiln-core/src/agent.rs

/// A task done by a model station. Every `AgentTask` is a `Task` by one blanket implementation.
pub trait AgentTask<C> {
    fn name(&self) -> &'static str;
    fn gates(&self) -> Vec<&dyn Gate<C>>;
    fn station(&self) -> &'static str;
    fn prompt(&self, cx: &C, problems: Option<&str>) -> String;
    fn guards(&self) -> Vec<&dyn Guard>;
    /// Runs the station under `policy` through the context's sandbox port; an error is the task's run.
    fn call(&self, cx: &mut C, prompt: &str, policy: &SandboxPolicy) -> Result<AgentOutput, Ran>;
    fn accept(&self, cx: &mut C, out: AgentOutput) -> Ran;
}

pub trait Guard {
    fn name(&self) -> &'static str;
    fn when(&self) -> When;                                           // Before | After
    fn limit(&self, _policy: &mut SandboxPolicy) {}                   // Before
    fn judge(&self, _out: &AgentOutput) -> Verdict { Verdict::Allow } // After
}

pub enum Verdict { Allow, Refuse(String), Retry(String) }

pub struct SandboxPolicy { pub allowed_tools: Vec<String>, pub disallowed_tools: Vec<String> }

pub struct AgentOutput { pub answer: Value, pub bundle: Option<PathBuf>, pub commits: Vec<String>, pub changed: Vec<PathBuf> }

pub struct Loop<C> { pub tasks: Vec<Box<dyn Task<C>>> }

impl<C: Context> Loop<C> {
    /// Runs the tasks on one item; what it found is the returned run, which borrows `self`.
    pub fn run<'a>(&'a self, item: Item, cx: &mut C) -> LoopRun<'a, C>;
}

/// A loop with its context hidden, so one flow's phases can hold loops of different contexts.
/// `Loop<C>` implements it for every `C: Context`, opening `C` from the item and the ports.
pub trait AnyLoop: Send + Sync {
    fn run<'a>(&'a self, item: Item, ports: &mut Ports) -> Box<dyn AnyLoopRun + 'a>;
}

/// A product: its Linear team and repositories, worked in parallel with the others.
pub struct Product {
    pub name: String, pub team: String, pub repos: Vec<String>,
    pub flows: Vec<FlowPipeline>,
    pub ideate: Option<Phase>,    // a phase of no flow
}

/// One stage of a flow, worked by the loop it holds. No other type names a loop.
pub struct Phase { pub name: PhaseName, pub r#loop: Box<dyn AnyLoop> }

pub enum PhaseName { Intake, Plan, Build, Merge, Deploy, Ideate }   // the daemon's key: wake-ups, workers, watchdog, rows

/// The pipeline an issue's triage chose: intake, plan if the flow has it, build, merge, deploy.
/// `FlowPipeline::new` refuses any other order, a missing phase other than plan, or one listed twice.
pub struct FlowPipeline { pub flow: Flow, pub phases: Vec<Phase> }  // in order
```

Each loop has its own context type `C`: its facts and its ports (Linear, GitHub, git, the sandbox runner, the store). No loop
sees another loop's context.

Gates come in two kinds, both deterministic. A **fact gate** reads what the context already holds (a record at the head, the
PR's state, the issue's state) and is pure; a gate that one loop alone uses lives beside that loop in `kiln-runtime` (since
`2026-12-26-kiln-core-building-blocks-design.md`), and what the loops share, like `place()` and `approval()`, in `kiln-core`. A
**program gate** runs a fixed program through the context's ports (`gate.py red` in a gate sandbox, `just test` on the
integration branch); it is implemented in `kiln`. A program gate that passes posts its record, so a later pass's check reads
the record instead of running the program again.

`Task::run` of an agent task is a blanket implementation, written once: it applies the before guards to the sandbox policy,
runs the station, asks every after guard, and calls `accept` only when all allow.

### Runs

What runs and what a run found are apart. `Product`, `FlowPipeline`, `Phase`, `Loop`, `Task`, `Gate` and `Guard` are the
definitions: built once from `kiln.toml` when the daemon starts, holding no state, never changed. Each has a run class that
holds a read-only reference (`&'a`) to it and the state of one execution of it:

```rust
// kiln-core/src/run.rs: plain data, no I/O. A run borrows what it runs and never changes it.

/// One pass over a product's issues: where each one is.
pub struct ProductRun<'a> { pub product: &'a Product, pub flows: Vec<FlowRun<'a>> }

/// Where one issue is in its flow: today's `Placement`. `at` is the phase whose tasks are not all done (None: done).
pub struct FlowRun<'a> { pub flow: &'a FlowPipeline, pub issue: IssueId, pub at: Option<&'a Phase> }

/// One pass of a phase's loop, in one repository (in one product for intake and ideate): today's `*_passes` row.
pub struct PhaseRun<'a> { pub phase: &'a Phase, pub repo: Option<&'a str>, pub items: Vec<Box<dyn AnyLoopRun + 'a>> }

/// One item's run of a loop: the tasks it reached, in order, and how it ended.
pub struct LoopRun<'a, C> { pub r#loop: &'a Loop<C>, pub item: Item, pub tasks: Vec<TaskRun<'a, C>>, pub ended: Ended }

/// How a loop's run on one item ended. Only `LoopRun` holds one.
pub enum Ended {
    Finished,
    BlockedAt { task: &'static str, gate: &'static str, check: Check },
    FailedAt { task: &'static str, why: String },
    RefusedAt { task: &'static str, guard: &'static str, why: String },
    Stopped(Stop),
}

/// One task's run: every check of its gates, every run of the task, every guard's verdict.
pub struct TaskRun<'a, C> {
    pub task: &'a dyn Task<C>,
    pub checks: Vec<GateRun<'a, C>>,   // before the first run, then after each run
    pub ran: Vec<Ran>,                 // its length is the rounds used in this pass
    pub guards: Vec<GuardRun<'a>>,     // empty unless an agent task
}

pub struct GateRun<'a, C> { pub gate: &'a dyn Gate<C>, pub round: u32, pub check: Check }

pub struct GuardRun<'a> { pub guard: &'a dyn Guard, pub round: u32, pub verdict: Verdict }

/// A loop's run with its context hidden, as a `PhaseRun` holds it.
pub trait AnyLoopRun { fn item(&self) -> &Item; fn ended(&self) -> &Ended; }
```

![Runs](2026-12-17-tasks-gates-guards/runs.svg)

What this gives:

- **Definitions are shared, runs are not.** With products and repositories in parallel, every worker borrows the same
  definitions and owns its runs. The daemon builds the definitions once and runs its workers in a `std::thread::scope`, so a
  run's `'a` is no longer than the daemon's life; the definitions are `Send + Sync` (no `RefCell`, no counters inside a task).
- **State has one place.** Rounds used, a guard's retries, the checks a task went through: today they are locals of each
  pass and counters of the merge station. In a run they are fields, and the runner's tests read them.
- **How a run ended lives on `LoopRun` only.** No other run, definition or return value holds an `Ended`: `Loop::run`
  returns the `LoopRun`, and everything else reads `ended` from it. A pass that stops (`Ran::Stop`) has no field of its own:
  its `PhaseRun` stopped when its last `LoopRun` ended `Stopped`, and a pass row's `stopped_on` is read from there.
- **A run says what it ran by reference, not by name.** `Ended` keeps names (`&'static str`) because it is stored; a run
  reaches the task, gate or guard itself, so the GUI and the tests need no lookup by name.
- **A run is not kept across passes.** What carries from one pass to the next is still the records, the labels, Linear's
  states and the store's rows; a run is built in a pass and dropped at its end, after it is recorded.

## The runner

![The runner](2026-12-17-tasks-gates-guards/runner.svg)

`Loop::run` reads the context, then goes through the tasks in order, building the `LoopRun` it returns: a `TaskRun` for
each task it reaches, a `GateRun` for each check of a gate and a `GuardRun` for each guard's verdict. For each task:

1. Check its gates. If all pass, the task is done (a later pass resuming, or work that needed nothing): go to the next task.
2. A gate that says `Running` or `HandBack` ends the run with `BlockedAt`: `Running` waits for the next pass, `HandBack`
   hands the item to a person.
3. A gate that says `NotPassed` runs the task, then checks its gates again:
   - all pass: read the context again and go to the next task;
   - `NotPassed` again: the task runs once more with the gates' problems, while it has rounds left (see **Open questions**);
     then `BlockedAt` with a hand-back;
   - `Running` or `HandBack`: as in step 2.
4. A task whose `run` fails ends the run with `FailedAt`; a guard that refuses, with `RefusedAt`; a `Stop` ends the whole
   pass.
5. After the last task's gates pass, the run is `Finished`.

`LoopRun::ended` is set from the last `TaskRun`; nothing else decides it.

A task never starts while the gates of the task before it have not passed: that is what *blocked by gates* means.

Gates are checked in order and the check stops at the first that does not pass, so a cheap fact gate put first spares a
program gate's run. The context is read again only after a task that ran: one done already changed nothing.

An agent task's after guards: `Refuse` imports nothing and ends with `RefusedAt`; `Retry` runs the station once more, and a
second `Retry` counts as `Refuse` (today's "a bad answer is asked again once").

### Gates checked again inside a task

Some facts must still hold at the moment of an irreversible effect, not only when the task's gates were checked: the merge
loop reads each approval again before the dispatch and checks that `main` has not moved before `gh pr merge`; the implement
pass reads again before each push and post. Such a task calls the gate again inside `run` and returns `Failed` when it no
longer passes; nothing is written.

### Dry runs

Every loop has a `--dry-run` written by hand. In this design a task's `run` and a program gate reach the world only through
the context's ports, and a dry run gives them ports that record and change nothing, so a dry run is the same runner with
other ports. A program gate in a dry run does not run its program: it reports what it would run.

## The loops in this shape

The build phase's tasks per issue, in the implement flow:

| # | Task | Done when its gates pass | Agent task |
| --- | --- | --- | --- |
| 1 | Create workspace | the worktree exists, on the base | no |
| 2 | Write the failing tests | `gate.py red` passes (a red record in the history, or the trailer) | test-writer |
| 3 | Implement | `gate.py green` passes at the head (a green record at the head) | implement |
| 4 | Push | `origin/<branch>` is the head | no |
| 5 | Review | a passing review record at the head | reviewer |
| 6 | Capture the evidence | the evidence file for the head is saved | capture (app sandbox) |
| 7 | Check the evidence | a passing evidence check for the head | evidence-check |
| 8 | Open or edit the PR | a PR record at the head; the PR is open at the head | no |
| 9 | Prepare | the PR is `CLEAN`, CI and Sonar pass at its head (the merge station may move the head: then 3 to 8 are checked again) | merge station |
| 10 | Accept | an accepted, rejected or deferred record at the head | product owner |
| 11 | Move to review | the issue is in the review state | no |

A rejection makes 3 to 10 not done again (a newer `rejected k` than their records), so the same list runs a rejection round. A
deferral hands back at 10. The docs and tests flows' build phases are lists of their own: the writer with `gate.py docs`, or
the test-writer with `gate.py tests`, then 4 onwards without 10. The CI flow's: the change under its reversed guard, then 4,
5, 8, 9 and 11.

The deploy loop's tasks per merge group: *wait for the deploy* (gate: `judge()` says it went through, and the live site
answers as it should), *post deployed* (gate: the `deployed` record), *close the issue* (gate: the issue is done and the
label gone), *remove the worktree* (gate: no worktree or branch). A failed deploy is the first gate's `HandBack`.

The merge loop: *post missing records* (gate: `missing_records()` finds none), *list approved PRs* (gate per PR:
`approval()` says a person approved this head), *build the batch* (gate: the integration branch holds every approved head
and one version commit), *test the batch* (gate: `just test` and the format check pass), *open the integration PR*, *wait for
CI* (gate: every required check passes, the PR is `CLEAN`), *merge* (gate: the integration PR is merged), *post merged*.

Intake: *triage* (agent: triage station; gate: a counting feasible record, the label and the working state, or a hand-back).
Plan, in the flows that have it: *write the plan* (agent: planner; gates: the plan's checks and, for the tests flow,
`gate.py faults`) and *post the plan* (gate: a counting plan record).
Ideate: *propose* (agent: ideate station; gate: `select()` leaves proposals to file) and *file proposals* (gate: each is in
`Proposed`).

## Recording

Each loop run is stored when it is over, through `AnyLoopRun::view()`: a `RunView` that names the run's tasks, rounds,
checks and verdicts and borrows its `Ended`, so how the run ended still lives on `LoopRun` alone. `store/runs.rs` writes it
in one transaction into five additive tables, with no foreign keys (as elsewhere in the store):

| Table | One row per | Columns |
| --- | --- | --- |
| `loop_runs` | loop run | `id`, `repo`, `phase`, `item`, `at`, `ended` (finished, blocked, failed, refused, stopped), and the end's `task`, `gate`, `guard`, `check_kind`, `phrase`, `why` |
| `task_runs` | task reached | `run_id`, `seq`, `task` |
| `task_rounds` | run of a task | `run_id`, `seq`, `round`, `outcome` (ran, failed, refused, stop), `detail` |
| `gate_runs` | gate check | `run_id`, `seq`, `n`, `gate`, `round`, `check_kind` (passed, not_passed, running, hand_back), `why` |
| `guard_runs` | guard verdict | `run_id`, `seq`, `n`, `guard`, `round`, `verdict` (allow, refuse, retry), `why` |

Reasons are cut at 1000 characters; a station's prompt and output are never stored. Nothing reads the tables to decide
anything: they are for the GUI and the status table. The deploy loop records each action's run beside its
`deploy_actions` row; a dry run records nothing. Each loop records its runs as it moves onto the runner, and today's rows
(`*_passes.stopped_on`, `station_attempts.detail`) stay as they are.

## Order and checks

Each step is test-driven and passes `just check` on its own:

1. `kiln-core/src/task.rs` and `run.rs`: the traits, `Check`, `Ran`, `Loop::run` and the run classes (`LoopRun` with its
   `Ended`, `TaskRun`, `GateRun`), with tests of the runner over fake tasks and gates that read the returned run (order; a task whose
   gates pass is not run and has one `GateRun`; a task is run, then its gates checked again; a second `NotPassed` hands back
   with two `Ran`s; `Running` waits; a gate checked again inside a task). `PhaseRun` comes with step 3,
   `ProductRun` and `FlowRun` with step 6.
2. `AgentTask`, `Guard` and `GuardRun`, with the blanket `run` over a fake station: before guards reach the policy, every after guard is
   asked, `Refuse` imports nothing, a second `Retry` refuses.
3. The deploy loop on the runner (it already has named steps and a plan). Its tests stay as they are and pass. Built so far:
   each action's writes (`deploy/tasks.rs`), each write a task whose gate reads the pass's own facts, so no new read is made.
   The plan (which issues, the groups, `judge()` and the live site) is still `plan_pass`; turning *wait for the deploy* into
   the first task, with `judge()` as its gate and a failed deploy as its `HandBack`, is the rest of this step.
4. The build phase (today's implement loop), one flow at a time (docs, tests, implement), its `Step` turned into tasks,
   `gate.py` behind program gates, and the guards moved out of the import and the runner into `Guard`s.
5. Merge, then intake, plan and ideate. Intake and plan are already two loops, each with its own pass, switch, lock and
   command (`kiln intake once` and `[intake] enabled`, `kiln plan once` and `[plan] enabled`); each moves onto the runner
   on its own, triage first.
6. The flows' pipelines (`FlowPipeline`, `Phase` holding its loop) and the placement worked out from them; `place()`'s
   tests stay as they are and pass, so the shadow pass and the GUI see the same places. `LoopKind` and `place::Loop` go:
   the daemon's wake-ups, workers, watchdog, rows, webhook routes and command line key by `PhaseName`, and an issue's owner is
   `Option<PhaseName>`. The daemon's equivalence tests stay as they are and pass, and `parse()` reads every name stored
   today.
6a. The plan phase on its own: `PhaseName::Plan` with its own wake-ups and worker (today's `LoopKind::Plan`, already its
   own); an issue triaged feasible with no plan
   placed in it (today's owner is intake); the GUI's pipeline gains a Plan column between Intake and Build. A flow's
   pipeline may leave the phase out; its tests build a pipeline without it and show an issue going from intake to build,
   building in the primary repository, with its worktree made by *workspace*, and an issue with a person's plan passing
   through the phase without the planner.
7. A batch per flow: the merge loop's dispatch, records and resume read the integration PRs of one flow; its tests show two
   flows' approved PRs going into two batches, one after the other.
8. Blockers: the merge loop leaves out a PR whose issue has a blocker not done, and the deploy loop does not post `deployed` or
   close an issue before its blockers are done; a cancelled blocker hands the issue back in all three phases; the queue's
   blocker read (which tells cancelled from open) is shared by the three. Its tests show a blocked PR left out of a batch and
   taken by the first batch after its blocker's deploy, and a cancelled blocker handed back once in each phase.
9. Products and repositories in parallel: workers, locks and `daemon_loops` keyed by repository and phase (product and phase
   for intake and ideate); the pass tables gain the repository; a configured `integration_dir` made a parent; the heavy-step limit
   and a Claude stop shared across all. Its tests run two products, one of them with two repositories, at once over fakes, and
   show one repository's stop or slow build leaving the others to go on.
10. The CI flow, once CityLoom's triage and factory can name it (a note of its own).

Each loop moves in a pull request of its own.

## Open questions

- **The checks that are not gates** (see **Not gates**) are placed in the phase's loop above. Whether some of them belong to a
  task (rounds left, the heavy-step limit, which concern one task's run) is to be decided.
- **Fair shares.** How the heavy-step slots are shared (equal shares per repository, per product and then per repository, a
  weight per product, or first come while each gets at least one) is to be decided.
- **A blocker in the same batch.** Merge waits for a blocker to be *done*, that is deployed, so an issue and its blocker in the
  same repository and flow go out in two batches, one deploy apart. Letting them share one batch (one merge commit deploys
  both) would save a deploy; it is not proposed.
- **Who answers a cancelled blocker.** The hand-back waits for the label to be lifted. If the person lifts it and leaves the
  cancelled blocker in place, the next pass would hand back again; whether a person's comment after the hand-back (as a
  `continue` does in the build phase today) lets the issue go on past that blocker is to be decided.
- **Batches at once.** Batches are per flow and dispatched one at a time (see **A batch per flow**). Running two flows'
  batches at once would need `deploy_clear()` per flow, an open stop and an integration worktree per flow, and a way to tell
  which deploy covers which merge when two merges reach `main` close together. Not proposed.
- **Which flow goes first.** With several flows' batches ready, the order they are dispatched in (oldest approval first,
  a fixed order of flows, or round robin) is to be decided; oldest approval first is the nearest to today.
- **Where delivery ends.** The CI/CD agent's paths are at least CityLoom's `CI_CONFIGURATION`, which already holds the
  workflows, deploy job included. Whether they also hold `scripts/deploy-build.sh`, `deploy-upload.sh`, `deploy.sh` and
  `dockerfiles/` is to be decided. Those are files the deploy is built from, so a change to them deploys: the CI flow's
  deploy phase would then wait for a real deploy instead of finding nothing to deploy, and the flow would need a release
  level.
- **Who reviews the CI/CD agent.** The reviewer reads a diff of the checks themselves; whether it needs its own prompt for
  that, and what evidence a CI change has (the PR's own CI run, `just test-scripts`'s output), is part of the CI flow's note.
- **Skipping the plan for one issue.** The plan phase is optional per flow. Whether triage may also leave it out for one
  issue (a small change that needs no plan) would need a new line in its record, which **Non-goals** rules out for now.
- **Renaming what is typed and stored.** `LoopKind` goes in step 6, but `implement` stays readable as `Build` in the
  `wakeups` and `daemon_loops` rows, `[implement]` in `kiln.toml`, `kiln implement once` and the lock file `implement.lock`.
  Whether the daemon writes `build` from then on (and the GUI and the status table show it), and when the old name stops
  being read, is to be decided; changing it breaks configuration and schedules.
- **Hand-backs.** An issue handed back waits for a person in its phase; when a person answers, it carries on in the same phase.
  Whether a person may move an issue back to an earlier phase (today: a failed deploy moves it to working) is a move between
  phases the pipeline must allow.
- **Gates per item or per pass.** Implement and deploy work per issue or per group, merge per pass. Either `Loop<C>` runs once
  per item (the loop's context holds one item) or a loop has pass tasks and item tasks. The first is simpler and is assumed
  above.
- **Rounds.** How many times a task runs again after `NotPassed` is per kind today (`rounds.green`, `rounds.review`,
  `rounds.accept`, the merge station's counters). Whether that is a property of the task or of the loop is tied to the first
  question. A `TaskRun` counts the rounds of one pass; rounds across passes (a rejection round) are still counted from the
  records.
- **Before guards as data.** `SandboxPolicy` today is the argument list `claude_cmd.rs` builds. Turning it into a value the
  guards change is part of step 2; the argument lists it makes must stay byte for byte the same.
- **Where a retry counts.** "Asked again once" is per answer today; with several after guards, a retry from any of them is one
  retry in total.
