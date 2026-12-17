# Loops as tasks, gates and guards

Date: 2026-12-17. Status: waiting for approval.

## Intent

Give every loop one shape: a loop is a list of tasks run in order, each blocked by gates; a task run by an agent also has
guards. Today each loop has its own shape, and what blocks a task, or what an agent may do, is spread through its pass's
code.

## Terms

- **Loop**: intake, implement, merge, deploy or ideate. One pass runs its tasks once.
- **Task**: one unit of a loop's work, such as *create the workspace*, *post the deployed record* or *dispatch the batch*.
  A loop's tasks run in order.
- **Gate**: a condition a task needs before it may start. It reads the loop's context, changes nothing, and either opens or
  blocks. A blocked gate blocks its task and every task after it.
- **Agent task**: a task done by a model station (triage, planner, test-writer, implement, writer, reviewer, evidence-check,
  merge, product owner, ideate). It is a task: it has gates like any other.
- **Guard**: a limit on an agent task. A *before* guard limits what the agent may do while it runs; an *after* guard judges
  what it produced, and only output every after guard allows leaves the sandbox.

Gates decide *whether* a task runs; guards decide *what an agent may do and hand back*.

Two names are taken already, in the repository Kiln serves: `gate.py red|green|docs|tests` are **tasks** here (each blocked
by gates of its own), and CityLoom's guards (`dependency_guard.rs`, `i18n_guard.rs`, `ui_guard.rs`, the factory's
`guard.py` hook) are CityLoom's tests and hooks, not Kiln guards. Kiln's documentation says "Kiln guard" where it could be
read either way.

## Goals

- Every loop is a declared, ordered list of tasks; its shape can be read without reading its pass.
- A pass that stops says which task stopped and which gate or guard stopped it, as data, not only as text.
- An agent task cannot skip a guard: the run that checks them is written once, for every agent task.
- Gates are pure and live in `kiln-core`, beside the decisions that are already there.
- The same tests pass before and after each loop is moved.

## Non-goals

- No change to what any loop reads, writes or decides. This is a change of shape.
- No change to the records Kiln posts (`**Factory · …**`), which the skills and the other loops read.
- No change to the sandbox, the stations' prompts or the gates of the served repository (`gate.py`).
- No new store table in the first step (see **Recording**).
- No change to the daemon's queue, sweep or webhooks.

## What exists today

| Loop | Closest thing to tasks | Closest thing to gates | Shape |
| --- | --- | --- | --- |
| Implement | `implement::Step` (`CreateWorkspace`, `RedBuild`, `GreenGate`, `Review`, `Evidence`, `Prepare`, …) | `place()`'s steps 1 to 10 and `next_step()`, which pick one step from `IssueFacts`; `RoundK::Exhausted` | Picks one step, acts, reads again |
| Deploy | `deploy::pass::Action` (`PostDeployed`, `Finish`, `HandBack`, `Wait`), each a list of named steps (`run_steps`) | `partition()`, `judge()`, the live-site check and its window | Plan, then apply |
| Merge | Sections 1 to 6 of `merge/pass.rs` and steps 1 to 9 of `merge/integrate.rs`, in comments | `approval()`, `deploy_clear()`, `decide_dispatch()`, the open stop, step 7's checks | One long sequence |
| Intake | `triage_issue`, `plan_issue` | `room()`, `skip_reason()`, a counting feasible record, the plan's checks | Procedural |
| Ideate | the station, then the creation of issues | the room, "the list was read whole", `select()` | Procedural |

The agent tasks' guards exist too, in the sandbox runner, the import and the passes:

| Guard | Phase | Today |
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

Many gates are already pure functions in `kiln-core`. The order they are tried in, and the guards, are in the passes and
the runner.

## Approaches

1. **Leave the shapes as they are; document each loop.** No code change; the shapes still differ and stay unreadable as data.
2. **A task list per loop as data (an enum of tasks per loop), run by one function per loop.** Readable, but every loop
   writes its own runner, and nothing makes an agent task check its guards.
3. **`Task`, `Gate`, `AgentTask` and `Guard` as traits in `kiln-core`, one runner for every loop.** **Chosen**: one runner,
   one place where guards are checked, and the existing pure functions plug in as gates.

## The model

![The model](2026-12-17-tasks-gates-guards/model.svg)

```rust
// kiln-core/src/task.rs

pub trait Gate<C> {
    fn name(&self) -> &'static str;
    fn check(&self, cx: &C) -> Check;              // pure
}

pub enum Check {
    Open,
    Blocked(String),     // wait: nothing written, the next pass looks again
    HandBack(String),    // a person decides
    Stop(Stop),          // the whole pass ends (signed out, limit reached, an open merge stop)
}

pub trait Task<C> {
    fn name(&self) -> &'static str;
    fn gates(&self) -> &[&dyn Gate<C>];
    fn done(&self, cx: &C) -> bool;                // already done, from the records
    fn run(&self, cx: &mut C) -> Outcome;
}

pub enum Outcome {
    Done(String),
    Blocked(&'static str, Check),  // a gate checked again inside the task, just before an effect
    Failed(String),                // nothing was written
}

pub trait AgentTask<C>: Task<C> {
    fn station(&self) -> Station;
    fn prompt(&self, cx: &C) -> Prompt;
    fn guards(&self) -> &[&dyn Guard];
    fn accept(&self, cx: &mut C, out: AgentOutput) -> Outcome;
}

pub trait Guard {
    fn name(&self) -> &'static str;
    fn phase(&self) -> Phase;                                     // Before | After
    fn limit(&self, _policy: &mut SandboxPolicy) {}               // Before
    fn judge(&self, _out: &AgentOutput) -> Verdict { Verdict::Allow } // After
}

pub enum Verdict { Allow, Refuse(String), Retry(String) }

pub struct AgentOutput { pub answer: Value, pub bundle: Option<GitBundle>, pub commits: Vec<CommitInfo>, pub changed: Vec<PathBuf> }

pub struct Loop<C> { pub kind: LoopKind, pub tasks: Vec<Box<dyn Task<C>>> }

pub enum Ended {
    Finished,
    BlockedAt { task: &'static str, gate: &'static str, check: Check },
    FailedAt { task: &'static str, why: String },
}
```

Each loop has its own context type `C`: its facts and its ports (Linear, GitHub, git, the sandbox runner, the store). No loop
sees another loop's context.

`Task::run` of an agent task is a blanket implementation, written once: it applies the before guards to the sandbox policy,
runs the station, asks every after guard, and calls `accept` only when all allow. `kiln-core` holds the traits and the gates;
the agent tasks' `run`, the ports and the guards that read a sandbox are implemented in `kiln`, since `kiln-core` does no I/O.

## The runner

![The runner](2026-12-17-tasks-gates-guards/runner.svg)

`Loop::run` reads the context, then goes through the tasks in order:

1. A task whose `done` holds is skipped.
2. Otherwise its gates are checked in order; the first that is not `Open` ends the run with `BlockedAt`. `Blocked` waits for
   the next pass, `HandBack` hands the item to a person, `Stop` ends the whole pass, as the passes do today.
3. With every gate open the task runs. `Done` records what it did and reads the context again; `Blocked` and `Failed` end the
   run.
4. After the last task the run is `Finished`.

An agent task's after guards: `Refuse` imports nothing and hands back; `Retry` runs the station once more, and a second
`Retry` counts as `Refuse` (today's "a bad answer is asked again once").

### Why `done`

Passes stop part way on purpose (a gate still running, CI pending, a signal), and the next pass starts from the first task
again. Each task must know from the records that it happened, and not repeat it. Today each pass does this in its own way
(the implement pass reads again before every write; the intake pass completes a label or a move a cut-short pass left).
`done` is where it goes.

### Gates checked again

Some checks must hold at the moment of an irreversible effect, not only when the task starts: the merge loop reads each
approval again before the dispatch, and checks that `main` has not moved before `gh pr merge`; the implement pass reads
again before each push and post. Such a task calls the gate again inside `run` and returns `Outcome::Blocked(gate, check)`
when it no longer opens.

### Dry runs

Every loop has a `--dry-run` written by hand. In this design a task's `run` reaches the world only through its context's
ports, and a dry run gives it ports that record and change nothing, so a dry run is the same runner with other ports. The
deploy loop's plan and apply split stays inside its tasks.

## The loops in this shape

The implement loop's tasks per issue (code flow):

| # | Task | `done` when | Gates | Agent task |
| --- | --- | --- | --- | --- |
| 1 | Create workspace | the worktree exists | a counting plan | no |
| 2 | Red | a red record in the history, or the trailer | flow is code | test-writer |
| 3 | Red gate | a red record | the heavy-step limit | no (`gate.py red`, gate sandbox) |
| 4 | Implement | a commit after red | rounds left | implement |
| 5 | Green gate and push | a green record at the head | the heavy-step limit | no (`gate.py green`) |
| 6 | Review | a passing review at the head | review rounds left | reviewer |
| 7 | Evidence and PR | a PR record at the head | none | capture, evidence-check |
| 8 | Prepare | the PR is CLEAN with CI and Sonar | merge rounds left | merge station |
| 9 | Accept | an accepted, rejected or deferred record at the head | eligible, not deferred | product owner |
| 10 | Move to review | the issue is in review | none | no |

A rejection makes tasks 4 to 9 not done again (a newer `rejected k` than their records), so the same list runs a rejection
round. The docs and tests flows are lists of their own (writer or test-writer, then `gate.py docs` or `gate.py tests`, then 6
onwards).

The deploy loop's tasks per merge group: *judge the deploy* (gates: not held by a label, `judge()` is `Ready`, the site
answers), *post deployed*, *move to done*, *remove the label*, *remove the worktree*; or the hand-back's three.

The merge loop: *post missing records*, *hand back red PRs*, *list approved PRs*, *dispatch* (gates: no open stop,
`deploy_clear`, `decide_dispatch`), then the integration run's steps 1 to 9 as tasks, each with its own gates.

Intake: *triage* (agent: triage station) and *plan* (agent: planner; after guards: the plan's checks and `gate.py faults`).
Ideate: *propose* (agent: ideate station; gates: room, the list read whole) and *file proposals* (after `select()`).

## Recording

`Ended::BlockedAt { task, gate, check }` and a refusing guard's name are what the GUI and the status table lack. The first step
keeps today's rows (`*_passes.stopped_on`, `station_attempts.detail`) and writes the task and gate or guard names into them in
a fixed form. A table of its own (one row per blocked run) is a later change, with its own note.

## Order and checks

Each step is test-driven and passes `just check` on its own:

1. `kiln-core/src/task.rs`: the traits, `Check`, `Outcome`, `Ended` and `Loop::run`, with tests of the runner over fake tasks
   (order, `done`, each kind of `Check`, a gate checked again).
2. `AgentTask` and `Guard`, with the blanket `run` over a fake station: before guards reach the policy, every after guard is
   asked, `Refuse` imports nothing, a second `Retry` refuses.
3. The deploy loop on the runner (it already has named steps and a plan). Its tests stay as they are and pass.
4. The implement loop, one flow at a time (docs, tests, code), its `Step` turned into tasks; the guards moved out of the
   import and the runner into `Guard`s.
5. Merge, then intake and ideate.

Each loop moves in a pull request of its own.

## Open questions

- **Gates per item or per pass.** Implement and deploy work per issue or per group, merge per pass. Either `Loop<C>` runs once
  per item (the loop's context holds one item) or a loop has pass tasks and item tasks. The first is simpler and is assumed
  above.
- **Before guards as data.** `SandboxPolicy` today is the argument list `claude_cmd.rs` builds. Turning it into a value the
  guards change is part of step 2; the argument lists it makes must stay byte for byte the same.
- **Where a retry counts.** "Asked again once" is per answer today; with several after guards, a retry from any of them is one
  retry in total.
