# Kiln: software design

- **Status:** describes Kiln as built on 2026-12-18, with stage 1 of the delivery line (2026-12-28) added. It is a record of the design, not a proposal. Changes to the design
  go in a note of their own under `docs/superpowers/specs/`, and this document is updated once they are built.
- **Owner:** the factory's owner.
- **Created:** 2026-12-18.
- **Where it lives:** `docs/design.md` in the Kiln repository. The operator's guide is under [`docs/guide/`](guide/running.md).

This document describes Kiln without tying it to one tracker, one code host or one product. It says **the tracker** for the system
that holds the work, a **work item** for one unit of work in it (an issue, a ticket, a story), **the code host** for
the service that holds the repositories, their pull requests (PRs), reviews, checks and CI runs, and **the served
repository** for the repository of the product Kiln ships. Today's tracker, code host and product, and what in Kiln is
still tied to them, are under [Today's tracker, code host and product](#todays-tracker-code-host-and-product). kiln-core uses these words; the `kiln-runtime`
crate, its database and its workbench still say "issue", and import kiln-core's tracker names under their old ones.

## Objective

Kiln runs the software factory's loops as one program. The factory is the line that takes a work item from the tracker to
a deployed change in a served repository. Kiln replaces the Claude Code skills that run the loops today, keeps their
records and checks, and refuses to act when it cannot tell that acting is safe.

## Background

The **software factory** is a line of agents that serves a repository: its settings, prompts and gate scripts
are in the factory folder, `factory_dir`, and the station prompts all products share in `agents_dir`. It
takes a work item through triage, a plan, failing tests, code, review, evidence, a pull request (PR), a merge and a deploy.
It runs as four Claude Code skills, `/factory-intake`, `/factory-implement`, `/factory-merge` and `/factory-deploy`, each
kept going by `/loop`.

Running the line as skills has three costs:

- **The coordination is itself done by a model.** Which work item goes next, whether a gate passed, whether a PR may merge:
  a model session decides each of these by following a runbook written in prose. A misread runbook step can push, merge
  or close the wrong thing, and nothing outside the session checks it.
- **Nothing runs without a session.** The loops stop when the session ends, hits a limit or loses context.
- **No record of what happened.** What a pass decided is spread across tracker comments, labels and PRs, and cannot be
  queried.

Kiln moves the coordination into code. A **station** (one agent's job, such as the planner or the reviewer) still runs as
a model, `claude -p`, inside a sandbox. Everything around the stations is ordinary, tested Rust code: choosing the work,
running the gates, pushing, opening PRs, merging, watching deploys, and posting records.

Kiln was built in phases, each one switched on separately:

1. **Shadow mode.** Kiln read what the factory reads and printed where it thought every work item was.
   Its answers were compared with the skills' own status table. Kiln wrote nothing outside its own database.
2. **Read-only stations.** Commands (since removed) ran the triage station in a sandbox and compared its
   verdict with the skill's.
3. **The loops, one at a time.** Deploy, intake, plan, merge, implement, ideate, feature and explore, each behind its own `enabled` switch, each
   first run as a dry run and then watched for one pass.
4. **The daemon and the workbench.** One long-running process with webhooks, and a web view of what Kiln has stored, which writes only which projects are
   paused (`project_pauses`).

### Related documents

- [The operator's guide](guide/running.md): how to run and watch the daemon; exit codes; what is still unproven.
- `docs/superpowers/specs/2026-12-17-tasks-gates-guards-design.md`: the model of flows, phases, loops, tasks, gates and
  guards, with its diagrams in the folder of the same name. Status: approved, partly built.
- `docs/superpowers/specs/2026-12-18-gui-around-the-model-design.md`: the workbench's pipeline, work item and run pages.
- `docs/superpowers/specs/2026-12-13-cityloom-structure-design.md`: how Kiln reads today's served repository's layout.
- `crates/kiln-runtime/factory/cityloom/` in the Kiln repository: CityLoom's factory folder (`config.json`, `scripts/`).
- `crates/kiln-runtime/factory/agents/`: the station prompts every product shares (`agents_dir`).

## Goals

- **The line moves with no session open.** Once a loop is switched on, work items go from ready to deployed with no person
  and no model deciding what happens next. A person is needed only where the factory needs one: approving a plan,
  approving a PR and answering a hand-back.
- **No model decides whether something is done.** Every "done" is a gate: a read of a record, a PR's state or a branch,
  or a fixed program such as `gate.py green`. A station's judgement (a review, an acceptance) is posted as a record, and
  a gate reads that record.
- **An irreversible step happens only after a fresh read.** The irreversible steps are pushes, opening or editing a PR,
  merging, and posting to the tracker. Before each one, Kiln reads the current state again. A killed pass can be started
  again and repeats none of them.
- **Branch code never runs on the host.** A branch is written by models, so its code is treated as hostile.
- **Kiln and the skills are interchangeable.** Kiln posts the same `**Factory · …**` records the skills post, in the same
  shapes. A loop can be handed back to its skill (or taken from it) between two passes, and the other loops read its
  records unchanged.
- **Every pass is recorded.** What each pass decided and why goes into Kiln's database, where the workbench
  reads it.

## Non-goals

- **Replacing the stations.** The station prompts (shared in `agents_dir`, replaced per repository in its factory
  folder) and the checks in a factory folder's `scripts/` are input to Kiln. Kiln runs them; it does not change them.
- **Merging on a model's word.** In Kiln, only a person's approval of a PR's current head merges it. The product owner's
  `accepted` record is advice. (The `factory-merge` skill does merge on acceptance; Kiln does not port that.)
- **A hosted service.** Kiln runs on one machine the owner controls (launchd on a Mac is the documented setup). There is
  no multi-user mode, no remote API and no authentication other than the workbench's token for hidden tests.
- **Working on several machines at once.** Every lock is a file beside the database.
- **Writing from the workbench**, except pauses. The workbench writes whether a project is paused (`project_pauses`) and
  nothing else: nothing more in the database, and nothing to the tracker, the code host or git. That request takes no
  token; its `Host` and `Origin` checks stop web pages, not programs on the machine.

## Scenarios

1. **An enhancement goes out with no one watching.** A person moves a work item to the tracker's ready state. On the next
   sweep, the intake triages it as feasible for the code flow, and the plan loop posts the plan and makes the worktree. The implement loop
   runs the test-writer, the red gate, the implementer and the green gate, then pushes as the factory's own identity on the code host. It then runs the
   reviewer, captures the evidence, opens the PR and runs the merge station until the PR is green and `CLEAN`. The
   person approves the PR's head. The merge loop merges it in a batch, and the deploy loop watches the deploy, probes the
   site and closes the work item.
2. **A station goes wrong.** The implementer edits a test, or its bundle contains a credential. An after guard refuses
   the output, so nothing leaves the sandbox. The work item is handed back to a person with a label and a comment.
3. **The machine sleeps mid-pass.** launchd restarts the daemon (KeepAlive). The daemon notices the jump in the clock,
   runs a sweep, and every loop picks up from the records, the branches and its own database rows. No push or comment is
   made twice.
4. **A batch cannot be merged.** The last deploy is still running, or a check fails. The merge loop records a **stop**,
   which says what step stopped, why, and what state was left. Every later pass reads and records but merges nothing
   until the person fixes the state and closes the stop in Kiln's database ([Clearing a stop](guide/loops/merge.md#clearing-a-stop)).
5. **The owner wants to know where things stand.** They open `kiln-workbench`. It shows each project's pipeline, each work item's
   phase and loop runs, each run's gate and guard checks, and the daemon's health.

## Design

### Shape

The workspace has four crates:

| Crate | Role |
| --- | --- |
| `kiln-core` | What any loop is built from: the runner of tasks, gates and guards and the run types; the `Tracker`, `CodeHost`, `Sandbox` and `Provider` interfaces; and what every loop shares, such as where a work item is (`place`), its records and whose records count. No I/O. |
| `kiln-runtime` | The `kiln-runtime` daemon: configuration, the tracker, the code host, git, the sandbox, the gates, the loops and each loop's rules, the store. |
| `kiln-api` | The types the workbench's server and page share, and the store's tables, which the coordinator and the workbench both use. |
| `kiln-workbench` | The `kiln-workbench` command: an HTTP API over Kiln's SQLite file (read-only but for project pauses), and the Leptos front end, compiled to WebAssembly, that it serves. |

`crates/kiln-runtime/src` is grouped by feature (`intake`, `implement`, `merge`, `deploy`, `ideate`, `feature`, `explore`, `daemon`, `shadow`), with
the adapters beside them (the tracker's, `git`, `sandbox`, `gates`, `store`, `config`, `shared`). A loop's rules, the pure
decisions only it makes (triage's verdict, the implement loop's next step, the import checks, the merge plan and its
gates, the deploy's verdict), live in its folder and do no I/O. That is a convention there: the crate does not enforce it.

The loops reach the tracker only through kiln-core's `Tracker` trait (`kiln_core::tracker`), which is made of narrow
parts, so each loop asks for the part it uses and its tests fake only that:

- to read: `WorkItemSource` (a team's work items for placement), `QueueSource` (the queue's candidates and working work items),
  `WorkItemReader` (one work item's text for a station, and with `creator` who made it: a feature request starts only when a
  trusted person did, and is theirs to be told of), `TeamLister` (every work item of a team, for ideate and the reminders), `ProjectLister`
  (a team's projects), `TeamStates` (whether a team has a state), `WorkItemHistory` (every state and label change of one
  work item, each with its actor and time, complete or an error: plan approval, label release, reminders and `metrics` read
  who and when from it and nothing else), `TeamFactsLister` (a team's work items with their dates and relations, for
  `metrics`) and `OwnIdentity` (who the tracker's key is, so that Kiln's own moves never count as a person's);
- to write: `WorkItemWriter` (comments, states, labels), `WorkItemCreator` (a bug filed while building, a deploy's fix
  work item, and a feature's tasks), `ProposalWriter` (an ideate proposal) and `Notifier` (assign a work item to a person and
  mention them in a comment, and with `email_of` find the email of the person who made a request; apart from `WorkItemWriter`, so
  a loop asks only for what it uses).

A type that implements every part is a `Tracker`. A test holds that the Linear client is one. Kiln needs the tracker
to offer:

- work items grouped into teams and projects;
- named workflow states, and moving a work item between them;
- labels, added and read;
- comments with an author id, posted and read in order;
- relations between work items (children and blockers);
- work item creation, for the ideate and feature loops and for the fix of a failed deploy;
- who created a work item, and the email of a user, for the feature loop;
- optionally, signed webhooks for work item and comment changes.

The loops reach the code host, where pull requests, reviews, checks and CI runs live, through kiln-core's `CodeHost`
trait (`kiln_core::code_host`), made the same way:

- `PrSource` (a branch's factory PRs, for placement), `OpenPrs` (how many are open, for the queue) and `BranchHasPr`
  (whether a branch has a PR of any author);
- `PrReads` (the merge runbook's reads: a PR, its body, author, reviews and checks, a merged PR's commit, the newest
  post-merge run, a run's failed log and attempt, the integration PR);
- `PrHost` (what the merge station reads about one PR, and its one write: re-running a run's failed jobs).

Pushing, fetching and merging branches are not the host's: they go through git. Today three types each
implement some of the parts (see Open issues).

### Products, flows, phases and loops

The model is set out in full in the tasks, gates and guards note. In short:

- A **product** is a team in the tracker and the repositories on the code host it ships from. The first repository listed is the
  product's **primary**.
- A **flow** is the path a work item takes, chosen by its triage: code (a change to the product's code), docs, tests,
  or CI (a change to CI configuration only). The CI flow is planned, not built: it waits on the served repository's
  triage being able to say `Flow: ci` (see Timeline).
- Each flow is a pipeline of **phases**: intake, plan, build, merge, deploy. Intake is triage alone, the same in every
  flow. **Plan is optional**: a flow's pipeline may leave it out and go from intake straight to build. The code, docs
  and tests flows keep it, because their build phase works from the plan; whether the CI flow has one is for its own
  note. A work item whose plan a person already posted passes through the phase without the planner.
- Each phase has a **loop**. One pass of a loop works every work item in its phase.
- Intake, plan, ideate and feature run once per product, in the primary's clone. Build, merge and deploy run once per
  repository, and each takes only the work items whose plan names that repository (`Repo: owner/name`). A work item in
  a flow without a plan phase is built in the primary repository.
- A loop is an ordered list of **tasks**. A task is done when its **gates** pass. A gate is never a model: it reads facts
  or runs a fixed program. A task run by a model station is an **agent task**, which also has **guards**:
  - A *before* guard limits what the station may do while it runs (the sandbox policy and the deny globs).
  - An *after* guard judges what the station produced. Only output that every after guard allows leaves the sandbox.
- Each execution is recorded as a **run**: `LoopRun`, `TaskRun`, `GateRun` and `GuardRun`. A run holds a read-only
  reference to the thing it ran, and only `LoopRun` has an ending (`Ended`).

Where a work item is follows from its tracker state, its labels, its `**Factory · …**` comments, its worktree and its PR.
The pure function `kiln_core::place` computes it. Kiln keeps no state of its own that would change a placement: deleting
the database changes where no work item is placed.

**The board follows a hybrid model.** The PRD's twenty-odd states are not all tracker statuses. A real status exists only
where a person acts: the intake state (To triage), `Plan Review` (`linear.states.planReview`), `In Review` (the pull request
waits for a person's approval), `Handed Back` (`linear.states.handedBack`), and Done and Cancelled. Every other state
(Planning, Plan approved, In progress, Reviewing, In review by the agents, Integrate, Deploy) is a **place** that `place`
derives from the records, the worktree and the pull request, while the tracker shows the working state; Deploy failed is
the `deployFailed` label. Needs revision is not a status: a triage finding is a hand-back with the reason `triage`. The wait
labels stay an authority beside the `Handed Back` status, so a hand-back made before the status existed still waits, and the
status is for the board. `docs/diagrams/states.puml` and `tracker-states.puml` mark which is which. Both new statuses are
optional: without one the feature is off and the line behaves as before.

`Bug review` is a status too, for a bug an exploratory run found: a person's turn, left only by a person (to `To triage` or `Cancelled`). A run's own work item is made in the done state and never read by another loop.

A feature request is the exception: its five states (`Ideating`, `Needs answers`, `Spec review`, `Spec approved` and
`In delivery`) are all tracker statuses, Kiln's turns too, since a person makes the request in one and moves it between them.

The deploy loop runs its writes as tasks. For each work item, the plan loop runs the planner and posts the checked plan
as separate tasks. The implement loop selects tasks from fresh facts after each action and revisits earlier tasks when
needed. The other loops still run as passes with named steps (see Timeline).

### The loops

| Loop | What a live pass does |
| --- | --- |
| Intake | Takes work items from the queue (the ready state first, then triage and backlog when none is ready). Runs the triage station and posts its record, labels and state move; a feasible work item waits in the working state for the plan loop. A triage finding is a hand-back with the reason `triage`, and with `Handed Back` configured the work item moves there. |
| Plan | Plans the work items intake left feasible: runs the planner station, checks the plan and posts it (the tests flow is off), or hands the work item back. A plan posted at or after `[plan] require_approval_from` moves the work item to `Plan Review` and tells the person. Its sweep also releases the wait labels of a work item a person moved out of `Handed Back`, and sends the reminders. Its own switch (`[plan] enabled`), lock and pass rows, apart from intake's. |
| Build (implement) | Runs the docs and code flows (the tests flow is off): checks a new plan's approval before the worktree is made, then worktree, test-writer or writer, gates, implementer, review, evidence, the walkthrough, PR, merge station, product owner; moves the work item to `In Review` only with a walkthrough at the PR's head, and tells the person. A hand-back moves the work item to `Handed Back`. |
| Merge | Merges the PRs a person approved as one batch: an integration branch, one version commit, the tests, one integration PR, CI, then a merge commit made as the person. A red batch is bisected into smaller batches within `[merge] bisect_max_runs`: only the culprit is handed back, and no stop is recorded when one is found. It merges nothing over a red `main`, but for one case: `main` is red from a batch's failed deploy, and the dispatch is that batch's own open fix and nothing else (`merge::plan::red_main_is_its_own_fix`, asked by the pass and again by step 7.1 just before the merge), and the red commit was not itself merged that way (`merge_over_red`): a second red commit in a row waits for a person, while a red re-run of the same commit is the same failure. No model is involved. |
| Deploy | Waits for each batch's deploy (`[deploy] timeout_minutes`), probes the repository's `site`, posts `deployed` and closes the work items. When the deploy failed it hands them back and files one Urgent fix work item in the intake state, related to the batch and named in a `deploy-fix` record on each; when the fix is Done it closes the batch (`[deploy] file_fix`). |
| Ideate | A read-only station proposes new work items, which Kiln files in the tracker's proposal state. No other loop reads that state. |
| Feature | Turns a request a trusted person made in `Ideating` into tasks, one step an item a pass, with three read-only stations (`feature` asks and writes, `feature-review` reviews, `breakdown` splits): copies the request, asks its questions (`Needs answers`), writes the PRD and the specification and has each reviewed, waits in `Spec review` for a person's move to `Spec approved`, breaks the specification into tasks, has the breakdown reviewed and files them in the intake state (`In delivery`), and closes the request when every task is closed. Round limits, and three failed steps in a row, hand it back; the record names the status that releases it. It sends the reminders of its own two waits. |
| Explore | Once a day, one step a pass, each step a record on the run's own work item (`Exploratory run <date>`, in the done state), so a killed pass repeats nothing: a crawl of the app in English and fr-CA in the app sandbox; the read-only `explore` station, which drives the running app through a fixed vocabulary of browser actions and proposes candidate bugs as exact lists of actions; a replay of each in a fresh sandbox, twice, with no model, whose picture is the one filed; a fingerprint of page, language and observation against every `bug` item of the team in any state, and the read-only `dedupe` station against the rest; then at most `max_bugs` bugs filed in `Bug review`, related to the run, each with a `bug` record, and the person told once on the run item. After `max_failed_runs` failures in a row it pauses until a trusted person comments `resume`. Hand-backs do not apply: a run is no deliverable. |

Two commands run beside the daemon, by hand:

| Command | What it does |
| --- | --- |
| `kiln-runtime notify once` | Reminds the person a work item has waited for in `Plan Review`, `In Review` or `Handed Back`. Also a feature request in `Needs answers` or `Spec review`. The plan loop's sweep does the same, and the feature loop does it for those two. |
| `kiln-runtime metrics` | Read-only: lead time, human wait, change failure and hand-backs per month from the tracker's history, and the exploratory runs' counts and how their bugs were judged, stored in `metrics_months` for the workbench's overview card. No loop, lock or switch. |

The tracker's states (ready, triage, backlog, review, done, proposal, the optional `planReview` and `handedBack`, and the five of a feature request) are named
in the served repository's factory settings, not in Kiln. The `[budget]` cap is read before every station starts: a work item at
its token cap is handed back with the reason `budget`.

Every loop has the same safety rails:

- It refuses to run unless its section of `kiln.toml` says `enabled = true`.
- A dry run (`--dry-run`) writes nothing, takes no lock and runs no station.
- A lock file beside the database, `<kind>-<product>.lock` (for example `merge-cityloom.lock`; [how the name is
  made](guide/products.md#lock-files)), keeps two passes of the same loop for the same unit apart. A unit is a product, or the root repository when
  `kiln.toml` lists no products.
- Every live pass writes a row to a pass table, but for the feature loop, whose last run is only in `daemon_loops`.

### The daemon

`kiln-runtime` is one process with three parts:

- A **queue of wake-ups**, each naming its product.
- A **sweep** that runs every enabled loop for every product on a timer (every 600 s by default).
- A **worker** for each enabled loop and unit (a product, or the root repository when there are no products), so a slow
  product's pass does not hold up another product's pass of the same loop.
- An optional **webhook receiver** on 127.0.0.1, which turns code host and tracker events into wake-ups. It is reached
  from outside through a Cloudflare tunnel.

The sweep alone is enough to keep work moving, so the webhooks only make the line faster. The daemon handles failure as
follows:

- A pass that panics is recorded, and that product's loop backs off: 60 s at first, doubling to 10 minutes. Other
  products' runs of the loop go on.
- A pass that runs past its deadline makes the daemon exit with code 70, and launchd restarts it. That stops every
  product's runs; the timeout is recorded against that product's loop alone, so only it is backed off afterwards.
- SIGTERM lets a running pass finish for `grace_secs`, then interrupts it.

After a live loop run, the daemon records where every work item is (a shadow pass), at most every five minutes for each
repository. This is how the workbench keeps up with the loops, and how a project Kiln has not seen gets its row in
`project_pauses`, from `kiln.toml`.

### Storage

Kiln stores everything in one SQLite file at `db_path`. The tables are:

| Group | Tables |
| --- | --- |
| Decisions and placement | `decisions`, `steps`, `ports` |
| Passes | `intake_passes`, `plan_passes`, `implement_passes`, `merge_passes`, `ideate_passes` |
| Loop state | `merge_batches`, `merge_stops`, `merge_bisects`, `merge_bisected`, `merge_over_red`, `deploy_actions`, `implement_marks`, `implement_rounds`, `feature_failures` |
| Measures | `metrics_months` |
| Stations | `station_runs`, `station_attempts` |
| Runs | `loop_runs`, `task_runs`, `task_rounds`, `gate_runs`, `guard_runs` |
| Daemon | `wakeups`, `deliveries`, `daemon_unit_loops`, `hook_sources`, `daemon_meta` |

A missing table reads as empty, so the workbench works on an older database.

- `merge_bisects` holds one row per repository: the search for the work item that breaks CI (the batch it came from, the
  halves, the runs spent). `merge_bisected` lists the integration PRs a search closed on purpose, so that the recovery of a lost
  red report leaves them alone. Unlike the other batch rows, a search is **not** rebuilt from the records if the database is
  lost: it is dropped, and a red batch is handed back whole.
- `merge_over_red` lists the integration PRs merged over a red `main`, each with its merge commit. A row is written before the
  merge, without the commit, so that a pass killed in between leaves a trace; the commit is filled in after the merge, or read
  from GitHub by the next pass that finds `main` red. A red run of a listed commit lets nothing merge. It is **not** rebuilt if
  the database is lost: then only the `deploy-fix` records say that a batch was itself a fix.
- `metrics_months` holds one row per repository and month: the figures of the last `kiln-runtime metrics` run as JSON.
  The workbench opens the database read-only and never reaches the tracker, so its card reads this table.
- The credential proxy keeps a **cumulative token total per work item** in its usage file (not in the database), and answers
  it on its admin API (`GET /work-items/{id}/usage`). Kiln reads it before each station when `[budget]` is set.

The store uses SQLite's default rollback journal, with short `IMMEDIATE` transactions and a 10 s `busy_timeout`, instead
of WAL. This is a deliberate departure from the original design: a read-only open of a WAL database needs the `-wal` and
`-shm` files and cannot create them, and the workbench opens the file read-only.

### Diagrams

The editable PlantUML sources are in `docs/superpowers/specs/2026-12-17-tasks-gates-guards/`:

- `model.puml`: the in-memory model of products, flows, phases, loops, tasks, gates and guards.
- `runs.puml`: the run classes.
- `runner.puml`: the order in which one task is run.
- `pipelines.puml`: each flow's phases.

## Interfaces

- **Command line.** `kiln-runtime [--dry-run] --config <kiln.toml> [--root <repository>]` starts the daemon. The only
  commands are `kiln-runtime notify once` and `kiln-runtime metrics`. Reports go to stdout; progress and reasons go to
  stderr. The exit codes are listed in [the command line reference](reference/cli.md).
- **Configuration.** `kiln.toml` (example: `deploy/kiln.example.toml`) holds the products, the tracker's key file, the
  loop switches, `[runner]`, `[daemon]`, `[hooks]` and the workbench's `[workbench]`. `[daemon]`, `[hooks]`, `[ideate]`,
  `[feature]`, `[sandbox]`, `[runner.stations.*]`, `[plan]`, `[merge]`, `[deploy]`, `[notify]` and `[budget]` refuse a key they do not
  know; an unknown top-level key or table is ignored, as is an unknown key in the other sections. `[workbench]` is checked
  only by `kiln-workbench`, which refuses a key it does not know there. Stage 1 added `[plan] require_approval_from`,
  `[merge] bisect_max_runs` (0 turns the bisect off), `[deploy] timeout_minutes` and `file_fix` (false turns the fix off),
  `[notify]` (`owner`, a person per gate, `escalate_after_hours`, `escalate_max_reminders`) and `[budget]
  max_tokens_per_work_item`; and, in the factory's `config.json`, `linear.states.planReview`, `linear.states.handedBack` and
  `linear.labels.bug`. A configured state the team lacks refuses the loop's pass. The `config.json` of each served repository's
  `factory_dir` holds the factory's own settings (the tracker's team and states, rounds, the code host's repository and branches),
  and Kiln reads it from there, never from a checkout.
- **Records.** Kiln writes and reads `**Factory · …**` comments on work items, in the skills' shapes. These comments are the
  contract between Kiln, the skills and the person. Stage 1 added: `**Factory · walkthrough** \`<sha>\`` (the walkthrough is on
  the PR at that head), `**Factory · reminder** (<state>)` (a person was reminded), `**Factory · deploy-fix** <identifier>` (the
  Urgent fix filed for a failed deploy), `**Factory · handed back** (<station>)` with the reason on the first line of its
  text (the reason `budget` is a spent cap, `no person configured` a missing `[notify]` person), and
  `**Factory · deployed** <run> (with the fix <identifier>)` for a batch closed by its fix. Stage 2 added those of a
  feature request (`request`, `questions`, `ready`, `prd`, `spec`, `breakdown draft`, a review of each, and `breakdown`) and
  `**Factory · task** <feature id>` on each task. The skills ignore the ones they do not know.
- **Webhooks.** One route for the code host and one for the tracker answer, and each delivery's signature is checked against
  its source's secret.
- **Workbench.** `kiln-workbench` (config: the `[workbench]` table of `deploy/kiln.example.toml`) serves on 127.0.0.1 only. Its pages are the overview,
  the pipeline, a work item, a run (`#/run/<id>`), the projects (`#/projects`, to pause and resume them) and health.

## Dependencies

These are the things that are hard to change:

| Dependency | Used for |
| --- | --- |
| **The tracker** | Work items, their states, labels, relations and comments: the factory's source of truth. Reached through kiln-core's `Tracker` trait (see Shape). |
| **The served repository's factory folder** (`factory_dir`) | Replaced station prompts (`agents/`), the gate and batch scripts (`scripts/`: `gate.py`, `batch.py`, `faults.py`, `capture-app.sh`) and `config.json`, read from that folder, outside every checkout. CityLoom's is carried in `crates/kiln-runtime/factory/cityloom/`. The shared prompts are in `agents_dir`. |
| **The code host**, and `git` | Behind kiln-core's `CodeHost` trait: reading PRs, reviews and checks; pushing as the factory's own identity; merging as the person. |
| **Docker** | The sandboxes stations and gates run in (containers of the toolchain image), and what serves them: the credential proxy, OPA and a shared Postgres. It is behind kiln-core's `Sandbox` trait (create, set the network, exec, copy a file in or out, list, remove). Kiln provisions them with `crates/kiln-runtime/sandbox/provision.sh`. |
| **`claude -p`** | Running each station. It reaches the provider through the proxy, which adds the API key. |
| **SonarCloud** | The merge station reads its findings for the PR's head. |
| **launchd and Cloudflare Tunnel** | Keeping the daemon running, and reaching the webhook receiver. |
| **Crates** | `rusqlite` (bundled SQLite), `ureq` (HTTPS), `httparse` (the webhook receiver, the proxy and the workbench's server), `toml`, `serde_json`, Leptos 0.8 (the workbench). |

### Today's tracker, code host and product

- **Tracker: Linear.** It is reached through its GraphQL API at api.linear.app (`crates/kiln-runtime/src/linear/`). Personal
  API keys are sent with no `Bearer` prefix. Its webhook route is `/hooks/linear`.
- **Code host: GitHub.** It is reached through the `gh` command line and `git`. The factory acts as a GitHub App
  (pushes, PRs, evidence) and the merge is made as the person. Its webhook route is `/hooks/github`.
- **Product: CityLoom**, a Rust and WebAssembly street editor, from one repository.

What in Kiln is still tied to them:

| Tied to | Where |
| --- | --- |
| Linear | The webhook route and payload map, and the `linear.*` keys Kiln reads from the factory's `config.json`. |
| GitHub | The three adapters (`GitHub<R>`, `MergeReads<R>`, `AppGh`) and the `gh` commands behind them; the App's token and the `pushInsteadOf` rewrite to `https://github.com/`; clones from `https://github.com/<repo>.git`; the webhook route and kiln-core's payload map (`hooks_map`); the PR body's layout (`implement::pr_text`) and the shapes of checks and reviews that kiln-core and `merge::gates` judge; the `github.*` keys Kiln reads from the factory's `config.json`. |
| CityLoom | Without a `[workspace]`, the deploy loop probes `https://cityloom.app`. Before a batch or a build, the host checks look for CityLoom's toolchain (`just`, `npm`, `npx`, `docker`, `lsof`), and `provision.sh` provisions it in the sandbox (Chromium, the root and `tests/e2e` `npm ci`). The `cityloom-structure` note describes the layout Kiln reads. |

## Security

The **trust boundary** runs between code a person merged and code a model wrote. Everything on a branch, and everything
a station outputs, is untrusted.

- **Branch code runs only in sandboxes.** Each gate job and each evidence capture gets its own sandbox,
  `kiln-gate-<epoch>-<id>`, with a new database of its own on the shared Postgres. The network allows only the package
  registries while the branch's dependencies are fetched. Then the network is closed for good, and the branch runs as a
  restricted user. A test proves the host's gate path is closed to the code flow.
- **A sandbox has no route out.** Its Docker network is internal, belongs to one work item, and has no address on the Docker
  host. Kiln refuses a Docker Engine older than 28: 26 and older ignore the option that keeps the host off the network. Each
  time it changes what a sandbox may reach, it also checks that the address the host would have there belongs to a container
  (usually the proxy), or, seen from inside the sandbox, that no machine answers at it. The proxy is the only way to the
  registries and the provider, and it asks the policy (OPA) about each request: who is asking, for what, and how much they
  have used. A container the proxy does not know gets nothing.
- **Credentials stay out of the sandboxes.** A sandbox holds no code host, tracker or model-provider credential. A
  station's Claude has a placeholder key, which the proxy replaces with the real one. Every child process gets an
  allow-listed environment, so no tracker key or code host token reaches a gate or a hook. The source repository is mounted
  read-only with its git config, so that config must hold no credentials. Kiln refuses a remote URL that carries one, but
  does not inspect `url.*.insteadOf`, `url.*.pushInsteadOf`, `http.*.extraHeader` or `credential.*`.
- **What comes out of a sandbox is checked.** A station's commits come back as a git bundle and pass the import checks
  and the after guards. Before anything leaves the sandbox, Kiln looks for the API key's value in the bundle, the
  station's answer and the product owner's files: as it is, reversed, in hex (upper or lower case) and in base64 at any
  alignment. It cannot see a value that is split up, encrypted, encoded another way, or inside compressed data such as a
  picture or an archive. A key that cannot be read for this fails the run.
- **What runs on the host is merged code.** Pre-implement hooks are read from the main checkout, never from a worktree.
- **Writes have separate identities.**
  - The tracker: a dry run needs only a read-only key. The loops that post
    records, labels and state moves need a key with write access, in the same key file.
  - The tracker's key must belong to a dedicated Kiln user: Linear's history does not tell Kiln's own moves from a person's,
    and Kiln never counts its own user as an approver. Only a person in `allowed_authors` approves a plan.
  - Pushes are made as the factory's own identity on the code host.
  - The merge is made as the person, with `--match-head-commit`, and only while `origin/main` is where the batch started.
  - A comment counts as a person's only if its author is in `allowed_authors`.
- **Secret files.** Token and secret files must have mode 0600 (`[sandbox]`'s may also have 0400) and are refused otherwise.
  `[sandbox]`'s, and its `state_dir`, are also refused in a folder that sandboxes mount: the main checkout, the worktrees, the
  source repository and the tiles. No secret, address or payload is ever written to the log.
- **Webhooks.** The receiver binds to loopback only. Each delivery's signature is checked against its source's secret.
- **The workbench.** It binds to loopback only, checks the `Host` and `Origin` headers, accepts no write but a project's pause
  (`POST`), and answers with text only. The details of hidden tests are behind a separate bearer token, which the page keeps only in memory.
  A `bind` key in its configuration is refused.
- **TLS.** Kiln's HTTPS clients trust the Mozilla roots. If `SSL_CERT_FILE` names a PEM bundle, its certificates replace
  that list, for use behind a proxy that re-signs HTTPS.

**Known residual risk.** The code flow's provisioned stations (test-writer, implementer and product owner) run Claude and the
branch's code under one user, so branch code can do what the station can:

- It can call the provider through the proxy and spend the quota, up to the policy's limits. It cannot read the key.
- It can use its work item's databases as it likes. The statement timeout is only a default that a role can lift; the limit
  that holds is the role's number of connections. The password in a sandbox's `DATABASE_URL` can appear in its output, but it
  works only on Kiln's internal networks.
- It can write to Claude's output through `/proc/<pid>/fd/1` and so forge the result Kiln reads. A forged answer still
  meets the same checks as a real one, but a forged sign-in failure stops the pass.

Two Kiln daemons that share one Docker host are unsupported: each would treat the other's service containers, networks
and database roles as its own.

## Privacy

Kiln stores work item keys, titles, states, PR numbers, tracker user ids (in `allowed_authors` and in decisions), and run
outcomes. It stores no webhook payloads. The one exception is a capture you switch on yourself (`[hooks] capture`, which
writes files with mode 0600) to compare real payloads with the fixtures. The database stays on the operator's machine.

## Logging and monitoring

- Each loop logs to stderr, and launchd sends that to a log file. Daemon lines start with `kiln-runtime daemon:`. They include
  one line for each webhook delivery and what became of it, and a line when a loop is refused or not run.
- A webhook source counts as **silent** when it has delivered nothing for `silent_secs` (1800 by default) while a sweep
  found work. The code host's silence is logged as a warning, once per window. The tracker's is logged only as `info`, because
  a tracker may not send events for the factory's own changes.
- The workbench's health page reads the daemon's records: when it started, each loop's last run and
  sweep, the queue, back-offs, and when each webhook source was last heard.
- Nothing sends alerts. The operator reads the workbench or the log.

## Constraints and service levels

No availability or latency targets are set; Kiln has one operator. The limits that do exist:

- At most five work items building and five PRs open at once, set by the factory. At most `heavy_limit` (5) heavy steps
  (gate sandboxes and app captures) run at once.
- Each loop has a watchdog deadline (`deadline_<loop>_secs`; ideate and feature: 3600). The sweep runs every 600 s.
- One merge batch is dispatched at a time, and only after the previous batch's deploy is recorded.

## Timeline

Built so far: shadow mode, the read-only stations, the deploy, intake, plan, merge, implement, ideate and feature loops (the last
not yet run on a real request), the daemon and
webhooks, the workbench, the runner, and runs recorded in the database. What remains comes from the tasks, gates and guards
note, and each step is its own PR with its own tests:

1. The remaining loops move onto the runner: build (one flow at a time), then merge, intake, ideate and feature.
2. Flow pipelines replace `LoopKind`. The daemon's keys become phases.
3. The optional plan phase: a flow may leave the phase out. (Planning has already left the intake loop for a loop of its
   own: `[plan] enabled`, `plan-<product>.lock`; and the workbench's pipeline has its Plan column.)
4. One merge batch per flow.
5. Blockers: merge and deploy wait for a work item's blockers, and a cancelled blocker hands the work item back.
6. Products and repositories worked in parallel.
7. The CI flow, once the served repository's triage can name it.

Every loop's first live pass is a milestone of its own: a dry run, then one watched pass.

## Open issues

- **A second tracker.** The loops use kiln-core's `Tracker` parts and the configuration's keys name no tracker, but the
  webhook route and the factory's `config.json` keys are named after Linear, the commands build a `LinearClient` by
  name, and nothing says which tracker a configuration is for. *Options:* a `tracker = "linear"` key choosing the implementation; or wait until
  a second tracker is needed. *Next step:* decide when a second tracker is wanted.
- **A second code host.** The loops use kiln-core's `CodeHost` parts and the configuration's keys name no host, but
  the adapters, the webhook payload map, the PR body and the check and review shapes are GitHub's (see Today's tracker,
  code host and product). *Options:* move the GitHub-shaped parsing behind the `CodeHost` parts; or
  wait until a second host is needed. *Next step:* the same decision as for a second tracker.
- **No whole code host.** The `CodeHost` parts are implemented by three of today's host's types: `GitHub<R>` (`PrSource`,
  `OpenPrs`, `BranchHasPr`), `MergeReads<R>` (`PrReads`) and `AppGh` (`PrHost`, acting as the factory's own identity). None of
  them is a whole `CodeHost`. The parts also disagree on errors: the first three return `SourceError`, the merge
  runbook's parts return text. *Options:* one type per identity (the factory's and the person's) implementing every part,
  with one error type; or keep the split, which follows who acts. *Next step:* decide with the identity question,
  since the merge itself must stay the person's.
- **A second product.** The host checks and `provision.sh` assume today's product's toolchain, and the deploy probe has
  a built-in default site. *Options:* name the host tools and the provisioning script in the served repository's factory
  settings, and make `site` required. *Next step:* the same decision as above.
- **No re-plan path.** Moving a work item from `Plan Review` back to the intake state returns the same plan to
  `Plan Review`. A person edits the issue or hands it back. Stage 2 added none:
  it only exempts the tasks of an approved specification from plan approval. *Next step:* decide, after the first live plan
  approvals, whether a rejected plan should be written again.
- **A fix moved to another team is not detected.** A fix work item that is Cancelled or deleted leaves its batch for a
  person, and the pass says so; one moved to another team is not told from one that is still open.
- **Change failure is over deployed batches.** A batch is a merge sha; its figures are read from its work items'
  `merged`, `deployed`, `handed back (deploy)` and `deploy-fix` records, so `metrics` reads the comments of every Done work
  item, about as many requests again as its histories. *Next step:* measure the cost on the first live run.
- **Settings checks.** `[intake]` and `[implement]` keys are still not checked for unknown names, unlike `[merge]`, `[deploy]`,
  `[plan]`, `[notify]` and `[budget]`. A `[notify]` email is resolved on first use, not when the settings are checked.
- **Unproven against the real world.** Many adapters have only run through fakes: real webhook payload shapes,
  the bundle import from a real sandbox, Claude through the proxy with the real key, Chromium in an offline sandbox, the code host's command-line client reaching the keychain under
  launchd, the merge loop's Resume path, and `capture-app.sh`; and the stage 1 Linear reads and writes (the issue history,
  mentions, user lookup by email, assignment, a priority on creation, the viewer, the metrics query and Linear's rate-limit
  answer). The operator's guide lists each one under "Unproven".
  *Next step:* a watched first live pass of each loop.
- **The product owner in the sandbox.** The served repository's `product-owner.md` still describes running on the host
  (Docker, a local server), so the product owner may answer `cannot-judge` until that section is adapted. *Next step:* a
  change to that file in the served repository.
- **Rebase and rejection rounds.** After a rebase, a rejection round's hand-back may misplace the newest green commit.
  *Options:* a `git cherry` fallback, or hand the work item back to a person. *Next step:* the fallback, before the first
  live batch.
- **Renaming `implement` to `build`** in stored rows, `kiln.toml`, the command and the lock file. This breaks existing
  configurations and schedules. *Options:* write the new name and read both, or keep the old name. Undecided.
- **License.** The repository has no `LICENSE` file, and no crate declares a `license`. *Next step:* the owner decides.
- The tasks, gates and guards note keeps its own list: how heavy-step slots are shared, which flow's batch goes first,
  who answers a cancelled blocker, and whether rounds belong to a task or a loop.

## Resolved issues

- **WAL or rollback journal.** Rollback, so that read-only readers work (see Storage).
- **Who merges.** Only a person's approval of the PR's head. Acceptance-based merging was not ported.
- **Neutral configuration keys.** `tracker_token_file`, `tracker_project_id`, `[hooks] tracker_secret_file`,
  `tracker_org` and `code_host_secret_file`. The old `linear_*` and `github_secret_file` names are still read, and
  setting both names of one key is refused.
- **The loop switches.** Each loop has its own `enabled` in `kiln.toml`. Kiln no longer reads
  the served repository's `owners.json`.

## Alternatives considered

- **Keep the skills and harden their runbooks.** Rejected: the coordination would still be a model's reading of prose,
  with no record and nothing running without a session.
- **A task list per loop as data, with one runner function per loop.** Rejected for one runner over the `Task`, `Gate`,
  `AgentTask` and `Guard` traits, so that guards are checked in one place for every agent task.
- **A split judge sandbox and app sandbox for the product owner.** Rejected by the owner for the scan-and-accept design
  under Security, with its residual risk stated.
- **WAL journal.** Rejected; see Storage.
- **Exposing the workbench beyond loopback.** Rejected: no bind option exists, and the operator is told never to tunnel the
  port.
