# Loops as tasks, gates and guards

Date: 2026-12-17. Status: waiting for approval.

## Intent

Give every loop one shape: a loop is a list of tasks run in order, each blocked by gates; a task run by an agent also has
guards. Today each loop has its own shape, and what says a task is done, or what an agent may do, is spread through its
pass's code.

## Terms

- **Loop**: intake, implement, merge, deploy or ideate. One pass runs its tasks once.
- **Task**: one unit of a loop's work, such as *write the failing tests*, *push the branch* or *post the deployed record*.
  A loop's tasks run in order.
- **Gate**: a check that a task's work is done. It is never run by a model: it reads facts (a record, a PR's state, a
  branch) or runs a fixed program (`gate.py red`, `just test`) and says passed or not. A task is done when its gates pass,
  and the next task is blocked until they do.
- **Agent task**: a task done by a model station (triage, planner, test-writer, implement, writer, reviewer, evidence-check,
  merge, product owner, ideate). It is a task: gates say when it is done, like any other.
- **Guard**: a limit on an agent task. A *before* guard limits what the agent may do while it runs; an *after* guard judges
  what it produced, and only output every after guard allows leaves the sandbox.

A task does the work; its gates check it is done; an agent task's guards limit how the agent does it.

A model's judgement is never a gate. The reviewer, the evidence check and the product owner are agent tasks; what they
decide is posted as a record, and a gate checks the record (for example, a passing review at the head).

Names in the repository Kiln serves: `gate.py red|green|docs|tests` and `gate.py faults` are gates in this sense, as the
factory already calls them. CityLoom's guards (`dependency_guard.rs`, `i18n_guard.rs`, `ui_guard.rs`, the factory's
`guard.py` hook) are CityLoom's tests and hooks, not Kiln guards; the first three are run by gates. Kiln's documentation
says "Kiln guard" where it could be read either way.

## Goals

- Every loop is a declared, ordered list of tasks; its shape can be read without reading its pass.
- A pass that stops says which task stopped and which gate or guard stopped it, as data, not only as text.
- A task is done exactly when its gates pass: the same check says a pass may skip it and that a run of it succeeded.
- An agent task cannot skip a guard: the run that checks them is written once, for every agent task.
- No gate is a model's call.
- The same tests pass before and after each loop is moved.

## Non-goals

- No change to what any loop reads, writes or decides. This is a change of shape.
- No change to the records Kiln posts (`**Factory · …**`), which the skills and the other loops read.
- No change to the sandbox, the stations' prompts or `gate.py`.
- No new store table in the first step (see **Recording**).
- No change to the daemon's queue, sweep or webhooks.

## What exists today

| Loop | Closest thing to tasks | Closest thing to gates (checks that work is done) | Shape |
| --- | --- | --- | --- |
| Implement | `implement::Step` (`CreateWorkspace`, `RedBuild`, `GreenGate`, `Review`, `Evidence`, `Prepare`, …) | `gate.py red`, `green`, `docs`, `tests`; the records at the head that `place()` and `next_step()` read (red, green, review, PR, accepted); the PR's CI, Sonar and `CLEAN` | Picks one step from the facts, acts, reads again |
| Deploy | `deploy::pass::Action` (`PostDeployed`, `Finish`, `HandBack`, `Wait`), each a list of named steps (`run_steps`) | `judge()` (the deploy run went through), the live-site check, the `deployed` record, the issue's state | Plan, then apply |
| Merge | Sections 1 to 6 of `merge/pass.rs` and steps 1 to 9 of `merge/integrate.rs`, in comments | `approval()` (a person approved this head), `just test` on the integration branch, the integration PR's checks, the `merged` records (`missing_records()`) | One long sequence |
| Intake | `triage_issue`, `plan_issue` | a counting feasible record and label; the plan's checks and `gate.py faults`; a counting plan record | Procedural |
| Ideate | the station, then the creation of issues | `select()` (no repeated title), the issues in `Proposed` | Procedural |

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

### Not gates

The passes also check things that say whether a task may run *now*, not whether work is done. They stay outside gates
(see **Open questions**):

- the heavy-step limit (`heavy_limit`) and a gate or capture still running;
- the queue's room (`caps_in_flight`, `caps_awaiting_approval`, `max_open`) and `--max`;
- a label that waits for a person, an open merge stop, a paused project;
- rounds left (`rounds.*`, `implement_rounds`);
- Claude signed out or its limit reached.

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
    fn gates(&self) -> &[&dyn Gate<C>];
    /// Does the work. `problems` is what the gates said after the last run, for a second round.
    fn run(&self, cx: &mut C, problems: Option<&str>) -> Ran;
}

pub enum Ran {
    Ran(String),
    Failed(String),      // nothing was written
    Stop(Stop),          // the whole pass ends (signed out, limit reached)
}

pub trait AgentTask<C>: Task<C> {
    fn station(&self) -> Station;
    fn prompt(&self, cx: &C, problems: Option<&str>) -> Prompt;
    fn guards(&self) -> &[&dyn Guard];
    fn accept(&self, cx: &mut C, out: AgentOutput) -> Ran;
}

pub trait Guard {
    fn name(&self) -> &'static str;
    fn phase(&self) -> Phase;                                         // Before | After
    fn limit(&self, _policy: &mut SandboxPolicy) {}                   // Before
    fn judge(&self, _out: &AgentOutput) -> Verdict { Verdict::Allow } // After
}

pub enum Verdict { Allow, Refuse(String), Retry(String) }

pub struct AgentOutput { pub answer: Value, pub bundle: Option<GitBundle>, pub commits: Vec<CommitInfo>, pub changed: Vec<PathBuf> }

pub struct Loop<C> { pub kind: LoopKind, pub tasks: Vec<Box<dyn Task<C>>> }

pub enum Ended {
    Finished,
    BlockedAt { task: &'static str, gate: &'static str, check: Check },
    FailedAt { task: &'static str, why: String },
    RefusedAt { task: &'static str, guard: &'static str, why: String },
    Stopped(Stop),
}
```

Each loop has its own context type `C`: its facts and its ports (Linear, GitHub, git, the sandbox runner, the store). No loop
sees another loop's context.

Gates come in two kinds, both deterministic. A **fact gate** reads what the context already holds (a record at the head, the
PR's state, the issue's state) and is pure; most live in `kiln-core`, beside `place()`, `approval()` and `judge()`. A
**program gate** runs a fixed program through the context's ports (`gate.py red` in a gate sandbox, `just test` on the
integration branch); it is implemented in `kiln`. A program gate that passes posts its record, so a later pass's check reads
the record instead of running the program again.

`Task::run` of an agent task is a blanket implementation, written once: it applies the before guards to the sandbox policy,
runs the station, asks every after guard, and calls `accept` only when all allow.

## The runner

![The runner](2026-12-17-tasks-gates-guards/runner.svg)

`Loop::run` reads the context, then goes through the tasks in order. For each task:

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

A task never starts while the gates of the task before it have not passed: that is what *blocked by gates* means.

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

The implement loop's tasks per issue (code flow):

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
deferral hands back at 10. The docs and tests flows are lists of their own: the writer with `gate.py docs`, or the
test-writer with `gate.py tests`, then 4 onwards.

The deploy loop's tasks per merge group: *wait for the deploy* (gate: `judge()` says it went through, and the live site
answers as it should), *post deployed* (gate: the `deployed` record), *close the issue* (gate: the issue is done and the
label gone), *remove the worktree* (gate: no worktree or branch). A failed deploy is the first gate's `HandBack`.

The merge loop: *post missing records* (gate: `missing_records()` finds none), *list approved PRs* (gate per PR:
`approval()` says a person approved this head), *build the batch* (gate: the integration branch holds every approved head
and one version commit), *test the batch* (gate: `just test` and the format check pass), *open the integration PR*, *wait for
CI* (gate: every required check passes, the PR is `CLEAN`), *merge* (gate: the integration PR is merged), *post merged*.

Intake: *triage* (agent: triage station; gate: a counting feasible record, the label and the working state, or a hand-back)
and *plan* (agent: planner; gates: the plan's checks and, for the tests flow, `gate.py faults`, then a counting plan record).
Ideate: *propose* (agent: ideate station; gate: `select()` leaves proposals to file) and *file proposals* (gate: each is in
`Proposed`).

## Recording

`Ended::BlockedAt { task, gate, check }` and `RefusedAt { task, guard, … }` are what the GUI and the status table lack. The
first step keeps today's rows (`*_passes.stopped_on`, `station_attempts.detail`) and writes the task and gate or guard names
into them in a fixed form. A table of its own (one row per blocked run) is a later change, with its own note.

## Order and checks

Each step is test-driven and passes `just check` on its own:

1. `kiln-core/src/task.rs`: the traits, `Check`, `Ran`, `Ended` and `Loop::run`, with tests of the runner over fake tasks
   and gates (order; a task whose gates pass is not run; a task is run, then its gates checked again; a second `NotPassed`
   hands back; `Running` waits; a gate checked again inside a task).
2. `AgentTask` and `Guard`, with the blanket `run` over a fake station: before guards reach the policy, every after guard is
   asked, `Refuse` imports nothing, a second `Retry` refuses.
3. The deploy loop on the runner (it already has named steps and a plan). Its tests stay as they are and pass.
4. The implement loop, one flow at a time (docs, tests, code), its `Step` turned into tasks, `gate.py` behind program gates,
   and the guards moved out of the import and the runner into `Guard`s.
5. Merge, then intake and ideate.

Each loop moves in a pull request of its own.

## Open questions

- **The checks that are not gates** (see **Not gates**): the heavy-step limit, the queue's room, wait labels, an open stop,
  rounds left, a Claude stop. They say *may this run now*, not *is it done*. One home is the loop: it decides which items to
  work and when to stop, before and between tasks. Another is a second list on a task beside its gates. To be decided.
- **Gates per item or per pass.** Implement and deploy work per issue or per group, merge per pass. Either `Loop<C>` runs once
  per item (the loop's context holds one item) or a loop has pass tasks and item tasks. The first is simpler and is assumed
  above.
- **Rounds.** How many times a task runs again after `NotPassed` is per kind today (`rounds.green`, `rounds.review`,
  `rounds.accept`, the merge station's counters). Whether that is a property of the task or of the loop is tied to the first
  question.
- **Before guards as data.** `SandboxPolicy` today is the argument list `claude_cmd.rs` builds. Turning it into a value the
  guards change is part of step 2; the argument lists it makes must stay byte for byte the same.
- **Where a retry counts.** "Asked again once" is per answer today; with several after guards, a retry from any of them is one
  retry in total.
