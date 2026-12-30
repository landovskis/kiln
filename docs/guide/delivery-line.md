# The delivery line: what a person does at each status

Stage 1 of the delivery line (`docs/superpowers/specs/2026-12-28-delivery-line-stage-1-design.md`) puts a status on the board
only where a person acts. Everything else is a place that `place` derives from the records, the worktree and the pull
request, so the tracker shows the working state while the line works.

```json
"linear": { "states": { "planReview": "Plan Review", "handedBack": "Handed Back" } }
```

- **`linear.states.planReview` and `linear.states.handedBack`** in the factory's `config.json`. Both are optional: without
  one, its feature is off and the line behaves as before (a hand-back is only a label and a record; a plan is never held).
  A blank or non-text value is a problem of the configuration. Create both states in the team first: the intake, plan,
  implement and merge passes check that a configured state exists and **refuse** (`the pass is refused: the team <team> has no
  state named ...`) before doing any work when it does not. Put them where you want them in the team's
  workflow; Kiln reads only the names.
- **The Linear API key must belong to a dedicated Kiln user.** Linear's history does not tell Kiln's own moves from a
  person's. Kiln never counts its own user (the key's `viewer`) as an approver, so with a person's own key that person's
  approvals and moves are not told from Kiln's: their approval of a plan is ignored. Give Kiln a user of its own, keep it
  in `allowed_authors` (its records must count), and approve with your own account.

## Plan Review

With `[plan] require_approval_from = "<RFC 3339 UTC time>"` set, a plan the plan loop posts at or after that time is held:
the work item moves to `Plan Review`, the person is notified ([Telling the person](#telling-the-person-notify)) and nothing is built. Plans posted earlier, and every
plan when the key is absent, are not held. The implement loop checks again before it makes the worktree, so a pass killed
between posting a plan and moving the work item cannot let an unapproved plan through: it moves the work item to `Plan
Review` itself. A history it cannot read, or a configuration without `linear.states.planReview`, builds nothing and says why.

- **To approve a plan**, move the work item from `Plan Review` to the working state (`In Progress`). The plan is approved
  when the work item's latest move out of `Plan Review` went to the working state, was made after the plan was posted, and
  was made by a person in `allowed_authors`. A bot, an app, an actor Linear does not identify, a person not in
  `allowed_authors` and Kiln's own user never approve. The work item's creator may approve its plan. Only a person counts:
  nothing a station writes does.
- **To reject a plan**, move the work item from `Plan Review` back to the intake state. **Stage 1 has no re-plan path:** the
  plan loop does not plan again, so the same plan returns to `Plan Review` with a new notification. To change a plan, a
  person edits the issue or hands the work item back; the planner's output is not asked for again by a rejection.

## Handed Back

A hand-back posts `**Factory · handed back** (<station>)` with the reason on the first line of its text, sets the label for
the kind (`needsReview`, `needsSetup` or `blocked`) and, when `linear.states.handedBack` is set, moves the work item to
`Handed Back`. The label stays an authority: a work item handed back before the status existed, or handed back by the skills,
keeps waiting by its label. A triage finding is a hand-back with the reason `triage` (for new work only; work items already
labelled keep their label and state). A work item already on main is never handed back; a failed deploy keeps its own rules
(see [A failed deploy](loops/deploy.md#a-failed-deploy)).

- **To resolve a hand-back**, move the work item out of `Handed Back` to the state you choose (or to Cancelled), after
  answering what the record asks. The plan loop's sweep then removes the wait labels the hand-back added: only when a person
  in `allowed_authors` made the move, only labels added before it, and nothing when the history cannot be read.
- **The release is part of the plan loop's sweep, and so are the reminders.** `linear.states.handedBack` therefore needs
  `[plan] enabled = true`. CityLoom has the plan loop off today: either turn it on (it plans the feasible work items intake
  leaves waiting, so check there is nothing it should not plan), or leave `linear.states.handedBack` out, or remove a
  held work item's label by hand after moving it. With the status set and the plan loop off, a moved work item stays held
  by its label.

## Telling the person: `[notify]`

```toml
[notify]
owner = "you@example.com"
plan = "planner@example.com"      # optional: a person for one gate instead of the owner
pull = "reviewer@example.com"
handback = "triager@example.com"
escalate_after_hours = 4
escalate_max_reminders = 3
```

When a loop moves a work item into `Plan Review`, `In Review` or `Handed Back` (or a feature request into `Needs answers` or
`Spec review`: see [Running the feature loop](loops/feature.md) for who is told; and a run of the [exploratory loop](loops/explore.md)
that filed bugs, once per run and on the run's work item, with the bugs listed, to the `owner` alone) it assigns the work item to the gate's person
if it has no assignee, and posts a comment that mentions them (`@[name](id)`); a work item already assigned to someone else
keeps its assignee, who is mentioned too. People are Linear users named by email, and the email is resolved to a user on first
use: a wrong or ambiguous email shows as a notification failure in the pass's errors, not when the settings are checked.
A notification follows the move it tells of and never fails it.

- **Without `[notify]`, nobody is told and nothing changes**, but for the feature loop, which is refused. With it, a plan or
  pull request gate that has no person (no `owner` and no key of its own) hands the work item back with the reason `no person
  configured`, naming the status to move it back to once there is one. The person is mentioned even when the work item could
  not be assigned to them. Unknown keys are refused, and a `[notify]` with a problem refuses the loops that notify.
- **Reminders.** A work item that has waited `escalate_after_hours` (default 4) in one of these states, or in `Bug review`, is mentioned
  again with `**Factory · reminder** (<state>)`, then once each period after the last one, at most `escalate_max_reminders`
  (default 3) times for one stay. The time in the state is read from the work item's history, so a restart does not reset it.
  A work item whose history or comments cannot be read is skipped, never reminded on a guess.
- **Who sends them.** The plan loop's sweep (so `[plan] enabled` must be on), the [feature loop](loops/feature.md)'s pass for
  its own two statuses, and `kiln-runtime notify once [--dry-run]
  --config <kiln.toml> [--root <repository>]` by hand: it takes `notify.lock` beside the database, prints one line per work
  item reminded, skipped (with the reason) or failed, and exits 0 (1 when a reminder failed, 2 when refused). A dry run
  sends nothing.

## The walkthrough

After the review passes and the evidence is captured, and before the work item moves to `In Review`, the implement loop runs
the **walkthrough** station (the [station prompt](../reference/factory-config.md#station-prompts) `walkthrough.md`; a read-only sandbox; `[runner.stations.walkthrough]`
overrides its model, memory and timeout). It reads the diff, the plan and the issue and writes: what changed, in what order to
read it, and where the evidence is. Kiln posts it as a comment on the pull request (its first line is `walkthrough for
<head sha>`), then records `**Factory · walkthrough** \`<head sha>\`` on the work item. The record is the gate: a work item
does not move to `In Review` until a trusted walkthrough record names the pull request's current head, so a new push makes it
stale and the next pass writes it again. The text is redacted for secrets and held to 60,000 characters (a pull request
comment holds 65,536); a walkthrough the station cannot give is a hand-back like any station's. A pass killed between the
comment and the record posts the comment again: one duplicate comment, never a second record. The prompt names no language
and Kiln checks and translates none: the text is as the station wrote it.

## Unproven until the first live pass

The new Linear reads and writes were built from Linear's public schema and its documentation, and have run only against
fakes. Watch each in a `--dry-run` and then in the first live pass:

- `Issue.history` (the history reader of plan approval, label release, reminders and metrics): its fields `actor { id app }`,
  `botActor { id }`, `fromState`, `toState`, `addedLabels` and `removedLabels`; how a person, an integration and an app are
  told apart (a `botActor` is a bot, `app: true` an app, `app: false` a person, anything else unknown and never an approver);
  and the order of the nodes (read newest first, then sorted by time: equal times from different nodes may be misordered if
  Linear lists them oldest first).
- The mention syntax `@[name](id)` in a `commentCreate` body: Linear documents it for its Zapier integration; if the API shows
  it as plain text the person is still named and the work item still assigned, but not notified by the mention.
- `users(filter: { email: { eq: ... } })` to resolve a person, and `issueUpdate` with `assigneeId` to assign.
- `issueCreate` with `priority`, for the deploy's Urgent fix work item.
- `viewer { id }`, which names Kiln's own user so that it never approves.
- The metrics facts query and the wording of Linear's rate-limit answer (see [Measuring the line](metrics.md)).
- The merge loop's and the deploy loop's behaviours with a real red batch and a real failed deploy.
