# The delivery line, stage 1 of the PRD

Status: draft, 2026-12-28. Implements stage 1 of milestone 1 in `docs/prd.md` (Linear and GitHub). Builds on
`2026-12-27-factory-settings-in-kiln-design.md` (phase 1) and, for what runs live, on
`2026-12-27-gates-under-bazel-design.md` (phase 2).

## Intent

The PRD asks for a line that takes a work item from the tracker to a deploy in under a day, with a person deciding only
where a wrong decision is costly. Most of that line is built: triage, plan, implement, review, evidence, the pull request,
a merge only after a person approves, and the deploy watch. This note changes the built line where the PRD needs more:
a person's approval of the plan, a guided walkthrough on the pull request, a failed batch that costs only its bad item,
a hand-back that shows on the board, a reminder to the person a work item waits for, a cost cap per work item, and the
lead time reported.

It covers `To triage` to `Done`. Ideation (a human's request to tasks) and exploratory testing are stages 2 and 3, with
notes of their own; a second tracker and code host are milestone 2.

## Goals

- A work item waits for a person only at the gates of R5 that stage 1 reaches: plan approval, pull request approval, and a
  hand-back. A person can see on the tracker's board what waits for them.
- A failed integration or deploy stops later batches and costs the least work (R8).
- The PRD's lead time, human wait time and change failure rate are computable from the tracker's history, for past work
  as well as new, so the baseline of open question Q1 can be read before anything is switched on.
- Nothing Kiln reads or writes changes meaning for a loop handed back to its skill, apart from the two new statuses
  named below.

## Non-goals

- Ideation, exploratory testing and independent-task breakdown (R11, R15): stages 2 and 3.
- Jira and GitLab (milestone 2). Nothing here names Linear or GitHub inside `kiln-core`.
- Making plan, implement and ideate run against CityLoom: phase 2 does that. This note's work is built and tested with
  fakes, and goes live when phase 2 enables those loops.
- A state machine in code. `kiln_core::place` stays the one function that says where a work item is.
- Reverting a deploy (PRD Q3).

## Anti-goals (failures even if it "works")

- A board status Kiln no longer keeps true: a work item shown as waiting for a person that no loop will pick up, or the
  reverse.
- A hand-back with no reason, or an approval Kiln inferred without being able to tell who gave it.
- A person approving the plan or the pull request being mistaken for a bot, or for the work's own author.
- A bisect that runs without end, or a cost cap that Kiln cannot read and so does not enforce.

## Constraints

- **Refuse when it cannot tell.** Where an approval, an author or an age cannot be read, the work item is treated as not
  approved and the pass says so, as the merge loop does today.
- **Where a work item is follows from the tracker, its records and the code host.** Kiln keeps no state of its own that
  would change a placement (`docs/design.md`). The new statuses are tracker states; `place` reads them like the others.
- **Same records as the skills.** New records follow the `**Factory · …**` shape. A new status is invisible to a skill,
  which is the point of a hand-back; the cost is that a loop handed back to its skill does not see work items in
  `Handed Back` or `Plan Review`.
- **Test-driven, and `kiln-core` stays free of a tracker's or host's names** (`CLAUDE.md`, `docs/design.md`).
- **The tracker has no history reader today.** `kiln-core`'s tracker parts read a work item's current state, labels and
  comments, not who moved it or when. Plan approval, the reminder and the metrics all need that, so it is built first
  (see Tracker history).
- Both new statuses must exist in the team before a loop that uses them is switched on; the settings check refuses
  otherwise, through `TeamStates::state_exists`.

## Approaches

How to build the delivery line's changes:

1. **Extend the built loops in place (chosen).** Each change is a delta to the loop that owns it, and moves onto the task,
   gate and guard runner only where that loop already runs on it. Each delta is testable alone and none waits for a
   rebuild of another loop.
2. Put the plan, implement and merge loops on the runner first, then add the changes. A cleaner end state, but it rebuilds
   the loops that phase 2 is still enabling, and delivers nothing meanwhile.
3. Replace `place` with an explicit state table from the PRD's state diagram. It would make the diagram the code, but
   contradicts `docs/design.md` (Kiln keeps no state of its own) and duplicates what the records already say.

How the board shows the PRD's states, chosen earlier with the owner:

- **Hybrid (chosen).** A status exists where a person acts. Where a loop acts, the place is derived by `place` from
  records, the worktree and the pull request, as today.
- All twenty-odd states as statuses: every team would create them, Jira would also need transitions, and `place` would
  have to be reconciled with each.
- Labels and records only: smallest change, but the board hides what waits for a person, and the lead time target depends
  on that.

## Design

### What the board shows

| PRD state | Stage 1 | How it is shown |
| --- | --- | --- |
| To triage | built | the `intake` state, and the `fallback` states (today `Todo`, `Triage`, `Backlog`) |
| Needs revision | merged into Handed back | a triage finding is a hand-back with the reason `triage` |
| Planning, Plan approved, In progress, Reviewing, In review (agent), Integrate | derived | `place` from records, worktree and PR; the tracker state is `working` (`In Progress`) until the pull request is open |
| Plan review | **new status** | `linear.states.planReview` |
| PR approval | built | the `review` state (`In Review`): the pull request is open and waits for a person |
| Deploy | derived | a merged pull request without a `deployed` record |
| Deploy failed | built | the `deployFailed` label; the work item stays in its state |
| Handed back | **new status** | `linear.states.handedBack`, with the reason in a comment and, as today, the label that names the kind (`needsReview`, `needsSetup`, `blocked`) |
| Done, Cancelled | built | Linear's closed states |

So the PRD's `states.puml` and `tracker-states.puml` show more statuses than exist; they are updated (see Documents to
update) to show which are real and which are places.

### Tracker history (what three features share) [call]

- A new tracker part, `WorkItemHistory`: for one work item, every state change and every label change, each with the
  actor (an id, and whether it is a person, a bot or an app) and the time, complete or an error. A truncated or unreadable
  history is an error, never a short list.
- Plan approval, the reminder timer and `metrics` read it and nothing else for who and when. A work item whose history
  cannot be read is treated as not approved, gets no reminder, and is left out of `metrics`, which counts how many it
  left out.

### Plan approval (R5, R13)

- After the plan loop posts a plan and checks it, it moves the work item to `Plan Review` instead of leaving it in
  `working`. This applies to plans posted at or after `[plan] require_approval_from` (an RFC 3339 UTC time; absent means
  off) [call, corrected while planning]. The time, not a boolean, is what leaves plans already in flight unaffected, and
  it is checked again by the implement loop (below), because a pass killed between posting the plan and moving the work
  item would otherwise leave an unapproved plan in `working`. Tasks of an approved specification will be exempt; stage 1
  has none, so every plan is held, and stage 2 adds the exemption.
- **The implement loop checks the approval before it creates the worktree**, the first irreversible step. A plan that is
  newer than `require_approval_from` and has no approval in the history is not built: the work item is moved to
  `Plan Review` and notified. A history that cannot be read stops the work item with the reason, and builds nothing.
- A person approves by moving the work item from `Plan Review` to `working`. A plan is **approved** when the work item's
  latest move out of `Plan Review`, read from the history, was made by a person who is among the trusted ids (`Trust`),
  and the plan record of that plan is the latest. The approver may be the work item's creator: R13's "not the author"
  concerns the pull request, whose author is an agent, and a team of one must be able to approve its own plan [call]. A person who
  wants changes moves it to the intake state with a comment, and the plan loop plans it again.
- `place` gets `Place::AwaitPlanApproval` (owner: no loop) for a work item in `Plan Review`. It is
  a wait for a person, like `WaitingForPerson`, and a gate, never a model, reads the move.
- A work item whose plan is older than `require_approval_from` is unaffected, whatever its state.

### Hand-back as a status (R5, R6, R8)

Every hand-back today posts a comment and sets a wait label (`needsReview`, `needsSetup`, `blocked`, `deployFailed`).
This note adds the status:

- A hand-back sets the work item's state to `Handed Back`, posts the reason as a `**Factory · hand-back**` record naming
  the loop and the reason, and keeps the label for the kind. A deploy failure stays where it is described under Failure.
- `place` step 2 holds for the status **or** a wait label [call]. The labels stay an authority, so every hand-back made
  before this change (a label on a work item in `working` or `In Review`) keeps waiting, and a loop handed back to its
  skill still sees it. The status is added for the board, and is not retroactive.
- A person resolves a hand-back by moving the work item to the state they choose, or to Cancelled. When a pass sees a work
  item has left `Handed Back`, it removes the labels the hand-back record names, so a moved item is not held by a label a
  person forgot [call].
- A triage finding, today a wait label with the state left alone, becomes a hand-back like the others, with the reason
  `triage`. Work items already labelled keep their label and state [call].
- A work item that is already on main is never handed back: after a merge, the failure labels apply instead.

### The walkthrough (R4)

- A new **walkthrough** station runs after the review passes and the evidence is captured, in a read-only sandbox. It reads
  the diff, the plan and the evidence and writes: what changed, in what order to read it, and where the evidence is.
- Kiln posts it on the pull request and records `**Factory · walkthrough**` with the head's sha. A fixed gate checks that
  the record is at the current head before the work item moves to `In Review`, so a person is never asked to review a
  head that has no walkthrough.
- A new push to the branch makes the walkthrough stale: the implement loop writes it again for the new head.
- The prompt is `<factory_dir>/agents/walkthrough.md`, in CityLoom's factory folder in this repository. A walkthrough
  that fails its check after the round limit is a hand-back.

### Failure is contained (R8)

- **Merge loop.** Today a red batch hands back every work item and records **no** stop (a stop is recorded only for a
  step that stopped the pass, such as a broken setup). Instead, when an integration pull
  request's CI fails, the loop **bisects** the batch [call], keeping every rule of the built merge loop: one batch at a
  time, dispatched only after the previous deploy is recorded.
  - The failed batch is split into two smaller batches, dispatched one after the other. Each is an ordinary batch: its own
    integration branch from the current `main`, one version commit, one integration pull request, its own deploy.
    The second half waits for the first half's deploy to be recorded, then is built on the new `main`.
  - A half that is red is split again. A red batch of one work item is the culprit: it is handed back (with the CI
    failure as the reason) and **no stop is recorded**, because the cause is known.
  - The search spends at most `[merge] bisect_max_runs` CI runs (default 3, counted over the whole search). When it runs
    out without a culprit, the remaining work items are handed back together and a stop is recorded: new behaviour, since
    CI that fails without a culprit is a problem for a person to look at before anything else merges.
  - The search's progress (the batch it came from, the halves, the runs spent) is stored in `merge_batches` beside the
    batches it already holds, and is rebuilt from the integration pull requests' records if the database is lost, as for
    every batch.
  - Before a half is merged, every head in it is checked still approved, as today.
- **Deploy loop.** A deploy that fails or times out is handed back as today: the `deployFailed` label, the
  `**Factory · handed back** (deploy)` record, and a move to `working` (the one hand-back that moves the state; the code
  is already on main, so it does not move to `Handed Back`). The deploy window, 120 minutes and fixed in
  `deploy/rules.rs` today, becomes `[deploy] timeout_minutes` (default 120). What is new is a **fix work item**: in the
  intake state (not the Triage state that `create_in_triage` uses, which intake reads only when nothing is ready), priority
  Urgent (the intake ranks Urgent first), related to each work item of the batch, and its identifier recorded on each as a
  `**Factory · deploy-fix**` record, trusted like every record.
  - The fix goes through the whole line like any work item: plan approval, review, a person's approval of its pull
    request. The stop that blocks later batches is the one that exists today: the merge loop's `deploy_clear` refuses to
    dispatch while a merged work item carries the `deployFailed` label, and a person clears it by removing that label
    (decided with the owner: a person looks at `main` before anything else merges, and ordinary approved batches may
    merge once it is cleared). No new stop record is written for a deploy failure.
  - When the fix work item is closed as Done, the deploy loop closes the batch's work items. A fix that is Cancelled, moved
    to another team or deleted leaves them for a person, and the pass says which.

### Notifying the person (R12)

- A new tracker part, `Notifier`, assigns a work item and posts a comment that mentions a person. It is separate from
  `WorkItemWriter`, so a loop asks only for what it uses.
- The loops call it when they move a work item into `Plan Review`, `In Review` or `Handed Back`.
- Who is mentioned comes from `[notify]`: one owner by default (a Linear user, named by email and resolved when the
  settings are checked), and a person per gate kind if given. An unassigned work item is assigned to that person; one
  already assigned to someone else keeps its assignee, and the assignee is mentioned as well [call]. A work item with no
  one to mention is handed back with the reason `no person configured`.
- A work item that has sat in one of those states for `[notify] escalate_after_hours` (default 4) gets a reminder, once
  per period, up to `escalate_max_reminders` (default 3) so that an ignored item does not become noise [call]. A
  `Handed Back` item is reminded like the others, whether or not a person has seen it. The time in the state is read from
  the history, not from the pass, so a restart does not reset it. Changing the assignee does not touch the state history
  that the metrics read.

### Measuring (R10)

- Definitions [call]: a request **starts** when its work item is created, in whatever state, and **ends** at the work
  item's last move to Done, which in the built line is after its deploy is recorded; Cancelled work items are left out,
  and a work item that was reopened counts from its creation to its last Done. A **valid bug** for the change failure rate
  is a work item with the `linear.labels.bug` label, created within 7 days and related to a batch's work item, that is
  not Cancelled. Past work has no `Plan Review` or `Handed Back`, so its human wait is the time in `In Review` plus the
  time a wait label was on, from the label history; the output says which kind of work each figure covers.
- A new read-only command, `kiln-runtime metrics`, reads the team's work items and their state history from the tracker and
  reports, per month: the lead time per request (median, and the distribution), the human wait time (time in
  `Plan Review`, `In Review` and `Handed Back` as a share of lead time), the change failure rate (a batch that failed its
  deploy, or has a fix work item or a valid bug related to it within 7 days), and the hand-back rate with its reasons.
  Cancelled work items are left out.
- Because it reads the tracker's own history, it runs over past work, which is how Q1's baseline is found, before any
  switch is turned on.
- `metrics` reads the tracker and writes its monthly figures to its own table in Kiln's database (`metrics_months`,
  defined in `kiln-api`'s store schema) [call, corrected while planning]: the workbench opens the database read-only and
  never reaches the tracker, so the overview card reads that table.

### The cost cap (R14)

- `[budget] max_tokens_per_work_item` (default off). The proxy today counts tokens per container per UTC day and per hour
  (`proxy/usage.rs`), and its admin API has no usage route. R14 asks for a budget per work item, so this step adds a
  **cumulative** per-work-item token counter in the proxy, persisted with the rest of its usage, and a read-only admin
  route for it [call]. Kiln reads it through a new method on the `Sandbox` trait that every station start already goes
  through, so no station caller changes. If that proves larger than a step, it moves to a note of its own and stage 1 ships without R14.
- Before a station starts, Kiln reads the count and, at or above the cap, hands the work item back with the reason
  `budget`. If the count cannot be read, Kiln refuses to start the station (refuse when it cannot tell).

### Settings

All in the factory's `config.json` and `kiln.toml`; the keys are the ones named above:
`linear.states.planReview`, `linear.states.handedBack`, `[plan] require_approval_from`, `[merge] bisect_max_runs`,
`[deploy] timeout_minutes`, `[notify]` (`owner`, per-gate people, `escalate_after_hours`), `[budget]
max_tokens_per_work_item`. Unknown keys are refused, as for every section.

## Order of building

Each step is deliverable and testable alone.

1. The two statuses in settings, `place` and the settings check (no behaviour change until a loop uses them).
2. `WorkItemHistory`, the tracker part that plan approval, the reminder and `metrics` all read.
3. Hand-back as a status.
4. `Notifier`, then notification on the three states.
5. Plan approval.
6. The walkthrough.
7. Bisect in the merge loop.
8. The deploy timeout, the fix work item and closing the batch.
9. `kiln-runtime metrics`, then the workbench card. This can start at any point after step 2 and gives Q1 its baseline.
10. The cost cap, with its proxy counter.

## Documents to update

- `docs/prd.md`: the answered Q-table is unaffected; the state diagrams change as below; Q1 is answered by step 9.
- `docs/diagrams/states.puml`, `docs/diagrams/tracker-states.puml`: show Needs revision as a Handed back reason, and mark
  which states are statuses and which are places.
- `docs/design.md`, once built: the loops table, the new records, the new settings, and the notifier and metrics.
- `docs/coordinator.md`: the new sections of `kiln.toml`, `kiln-runtime metrics`, and what a person does at each status.
- `deploy/kiln.example.toml`.

## Left to the builder

- The statuses' exact names (`Plan Review`, `Handed Back` are proposals) and where in the team's workflow they sit.
- How a person is told from a bot in Linear's history, and Linear's mention syntax; this note requires both to be readable
  and says to refuse when they are not.
- The bisect's search order (halving, or dropping one item at a time) within the run limit.
- Whether the walkthrough is the pull request body or a comment.
- The format of `metrics`' output, and the card's layout.
- Where a state's entry time is read from for the reminder.

## How it is checked

- Test-first, with a fake for each tracker and code host part, as the loops are tested today; `just test`, `just lint`.
- `just mutants-rules` over the rule files this adds (plan approval, bisect, the reminder timing, the cap), since a rule
  no test pins is a bug no test catches.
- A first watched live pass of each loop, with `--dry-run` first, as for every loop (`docs/coordinator.md`).
- Stage 1's exit, from the PRD: one work item goes through every gate on Linear and GitHub, and `kiln-runtime metrics`
  reports its lead time and human wait time.

## Calls made while writing

These were settled without the owner, after a reader's questions; each is marked `[call]` above. Change any that is wrong.

- A shared `WorkItemHistory` part, built before the features that read it.
- A plan approver is a trusted person and may be the work item's creator.
- Labels stay an authority for waiting; the status is added for the board and is not retroactive; Kiln clears a
  hand-back's labels when the item leaves `Handed Back`; a triage finding becomes a hand-back for new work only.
- The cost cap is a new cumulative per-work-item counter in the proxy, and may move to its own note.
- Bisect splits a failed batch into ordinary batches under the existing one-batch-at-a-time rule; a lone red item is the
  culprit and records no stop.
- A deploy-failure stop is cleared by a person (the owner's choice); the fix goes through the whole line.
- A notified person is a Linear user named by email; an existing assignee is kept and mentioned; reminders stop after three.
- The metrics definitions (start, end, reopened, valid bug, past work's human wait).

## Amendments after build

2026-12-29. What was built differs from the text above in these ways; the text above is left as it was written.

- **Bisect state is in `merge_bisects` and `merge_bisected`**, not in `merge_batches`, and it is **not rebuilt from the
  records** if the database is lost: the search is dropped and a red batch is handed back whole. `merge_bisected` lists the
  integration pull requests a search closed on purpose, so the recovery of a lost red report leaves them alone.
- **The record is `**Factory · handed back** (<station>)`**, the shape the skills already use, with the reason on the first
  line of its text, not a new `hand-back` record. A reason is `triage`, `budget`, `no person configured` and so on.
- **Reminders run in the plan loop's sweep** (and in `kiln-runtime notify once`), so the plan loop must be on for them, and
  so is the release of a hand-back's labels. CityLoom has the plan loop off today.
- **Emails are resolved to Linear users on first use**, not when the settings are checked: a wrong email shows as a failed
  notification. The settings check covers only that the configured states exist in the team.
- **The change failure rate is over deployed batches**, as the PRD defines it (the owner's decision). A batch is its merge
  sha; it is deployed at its earliest trusted `deployed` record and failed with a `handed back (deploy)` or `deploy-fix`
  record or a valid bug within 7 days of the deploy. The denominator of a month is the batches deployed in it plus those
  that failed their deploy and were never deployed in it; no such batch shows no rate. This replaces the text above, which
  counted a request. `metrics` now reads the comments of every Done work item, not only of those handed back.
- **A fix work item moved to another team is not detected**; one that is Cancelled, closed by hand or deleted leaves its
  batch for a person.
- **After a failed Deploy job, `main`'s newest Postsubmit run is red**, and the merge loop and the integrate runbook refuse to
  merge on a red `main`, so in stage 1 the fix cannot merge without a hand step (merge it by hand, or re-run the workflow if the
  failure was transient). Built since, in stage 2 (Task 8): a red newest run is accepted only if its head sha is the failed
  batch's merge sha, every merged undeployed work item has a `deploy-fix` record naming an open fix, and the dispatch holds
  only that fix's pull request. `docs/coordinator.md`, "A failed deploy", has the whole rule.
- **Stage 1 has no re-plan path.** A person who moves a work item from `Plan Review` to the intake state gets the same plan
  back in `Plan Review` with a new notification; to change a plan they edit the issue or hand the work item back. Kiln's own
  user never approves a plan, so the Linear key must belong to a dedicated Kiln user.
- **Off switches were added** for the new behaviour of the live loops: `[merge] bisect_max_runs = 0` and `[deploy]
  file_fix = false`. Unknown keys in `[merge]`, `[deploy]`, `[plan]`, `[notify]` and `[budget]` are refused; `[intake]` and
  `[implement]` keys are still not checked.
