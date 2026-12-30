# Kiln: product requirements

- **Status:** draft
- **Owner:** the factory's owner
- **Created:** 2026-12-28
- **Related:** `docs/design.md` describes Kiln as built; the [operator's guide](guide/running.md) says how to run it.

## Objective

Cut the time from an idea to a deployed change, without removing the people who must decide. Agents do the work between the
decisions; people make the decisions.

## What exists and what is new

Built (see `docs/design.md`): triage, planning, implementation with the red and green gates, review, evidence, the pull
request, the merge of a batch only after a person approves a PR head, the deploy watch, and ideate proposals. This PRD
added, each specified in a note under `docs/superpowers/specs/` first, as `docs/design.md` requires:

- in stage 1, a person's approval of the plan, the guided walkthrough on the pull request, notifying the person a state waits
  for and reminding them, the hand-back, stop and cancel rules, and the lead time and guardrail measures;
- in stage 2, ideation from a human's request: questions, PRD, specification, a person's approval of the specification, and
  the breakdown into tasks (the feature loop; it has not yet run on a real request);
- in stage 3, exploratory testing: a daily run against a sandbox build of `main`, whose bugs a person judges in `Bug review`
  (the exploratory loop; it has not yet run against a live tracker or a real model session).

## Target users

- **Software engineers** approve plans and pull requests, and resolve hand-backs.
- **Product owners** state the idea, answer the agent's questions and approve the specification.
- **Validation engineers** judge whether a bug the agent found in exploratory testing is real.

## Success metrics

The unit is the **request**: a feature work item made from a human's request (its lead time covers its tasks), or a
standalone work item (a bug, a fix) on its own. A cancelled work item is not counted.

| Goal | Metric | Target |
| ---- | ------ | ------ |
| Speed up development | Lead time: from the request's work item being created to its being Done (a feature is Done when every task is Done or Cancelled). Median per month. | < 1 day |
| Show where the time goes | Human wait time: the share of lead time spent in a state a person must act on. Reported beside lead time. | Reported, no target |
| Speed is not bought with quality | Change failure rate: the share of deployed batches that fail the pipeline or probe, or that have a valid bug or an Urgent fix work item linked to them within 7 days. | Set after the baseline (Q1) |
| Limits are not loosened to look good | Hand-back rate, with its reasons, and every change to a limit's value. Reported, not targeted: a hand-back is the safety valve. | Reported, no target |
| No gate is skipped | Merges to main of an integration pull request holding a head no person other than its author approved. | 0 |

Every request has a record from its first moment (the feature work item is created when the request is received), so lead
time is computable from recorded state changes, including the ideation stage.

## Assumptions

- The product's work is tracked in an issue tracker with states Kiln can read and write (Linear in milestone 1, Jira in
  milestone 2). The tracker's existing `Proposed` state is the ideate loop's output, which no loop reads; the flow's
  first state is `To triage`.
- The code host is GitHub in milestone 1 and GitLab in milestone 2. "Pull request" in this document means a GitHub pull
  request, and a GitLab merge request in milestone 2.
- The served repository has CI, a deploy pipeline triggered by a merge to main, and a health probe.
- A person is reachable. Lead time counts their wait, so slow people slow the line; R12 makes the wait visible.
- Agents run in sandboxes, and a branch an agent wrote is untrusted code. Security and privacy follow `docs/design.md`.

## Milestones

No dates are set yet. Milestone 1 is staged so that each stage can finish on its own.

### Milestone 1: End-to-end flow with Linear

- **Stage 1, the delivery line** (`To triage` to Done): plan approval, the walkthrough, the stop rules, the Cancelled and
  Deploy failed states, and notification. Exit: one work item goes through every gate on Linear and GitHub, and its lead
  time and human wait time are reported.
- **Stage 2, ideation:** a human's request to tasks in `To triage`, and the feature closed when its tasks are. Built, off by
  default (`[feature] enabled`), and not yet run on a real request. Exit: one request reaches In delivery.

  As built, a request is a feature work item with five tracker statuses of its own: `Ideating` (Kiln's turn), `Needs answers`
  and `Spec review` (a person's), `Spec approved` (Kiln's) and `In delivery` (its tasks'). A person makes it, in `Ideating`; Kiln
  copies its text once. It is closed as Done when every task is closed and one is Done, and as Cancelled when none is.
- **Stage 3, exploratory testing:** a scheduled run files bugs in `Bug review`. Exit: one run's bugs are judged. Built, off by
  default (`[explore] enabled`), and not yet run live.

  As built, a run is a work item of its own (`Exploratory run <date>`, in the done state, with a label), and every step it takes is
  a record on it, so a killed pass resumes and repeats nothing. A fixed crawl of the app in both languages feeds a read-only
  exploring station that drives a browser through a fixed vocabulary of actions; each candidate bug is replayed twice by a
  trusted script with no model, the picture is the replay's, and a fingerprint and a read-only duplicate station drop what is
  already known in any state. At most five new bugs a run are filed, each with its picture, and the person is told once per run.

The < 1 day target is judged on the monthly median once there are enough work items to read it; the milestone's exit
needs only that the metric is reported.

### Milestone 2: End-to-end flow with Jira and GitLab

Exit: the same, on Jira and GitLab. Needs the tracker and the code host to be configuration choices, which are open issues
in `docs/design.md`.

## Requirements

| ID | Requirement | User story | Importance | Acceptance criteria | Work item |
| -- | ----------- | ---------- | ---------- | ------------------- | --------- |
| R1 | Tracking in issue tracker | As a product owner, I want the work taken from the product's issue tracker | High | Every work item the flow touches is in the tracker, from the request's first moment; its state matches [the state diagram](./diagrams/states.puml). | |
| R2 | Reviewable in Git forge | As a software engineer, I want to review the work as a pull request | High | Every change reaches main only through an integration pull request whose batched heads a person other than their author approved, and whose CI passed. | |
| R3 | End-to-end flow | As a software engineer, I want the work to go from ideation to deploy with the human gates of R5 | High | One request completes the whole flow with no step done by hand other than the gates. | |
| R4 | Guided walkthrough of the pull request | As a software engineer, I want a guided walkthrough to orient myself in the pull request | High | The pull request carries a walkthrough (what changed, in what order to read it, the evidence) before it reaches PR approval. | |
| R5 | Human gates | As a software engineer, I want a person to decide where a wrong decision is costly | High | The flow waits for a person at: answers to the agent's questions, specification approval, plan approval (only for a work item that is not a task of an approved specification), pull request approval, bug validity, and every Handed back item. Nothing passes a gate until a person acts. As built, the specification is approved by a trusted person's move to `Spec approved`, which also stands for the plans of its tasks; Kiln's own moves never count. | |
| R6 | Bounded loops and waits | As a software engineer, I want every agent loop and wait to end | High | Every loop has a limit, including the question rounds and the reviews of a document (3 of each by default), three failed steps in a row on a request, the review loops, the turn limits, the exploratory run, the bisect of a failed batch and the deploy wait. A work item at a limit is Handed back with its reason, never advanced. Queue limits count: plan queue = Planning + Plan review; implement queue = Plan approved + In progress + Reviewing + In review + PR approval. | |
| R7 | Safe agent work | As a software engineer, I want agent-written code kept from harming the host or its own tests | High | Agent turns run in a sandbox. The red gate (new tests fail by assertion, not by a build error) and the green gate (new and existing tests, build and lint) are fixed programs. A work item is Handed back if the red gate never passes, or an implementer or a review fix changed a test file. | |
| R8 | Failure is contained | As a software engineer, I want a failure to cost the least work and tell me | High | A conflict or a changed head hands back that work item. When a batch's CI fails, Kiln bisects it (within a limit): the culprits are handed back and the other items retry in the next batch; if no culprit is found, the whole batch is handed back and a stop is recorded. A failed or timed-out deploy moves the batch to Deploy failed, files an Urgent fix work item and records a stop. No batch merges while a stop is open, until a person clears it. | |
| R9 | Recoverable and observable | As a product owner, I want to see where a work item is and have a crashed pass resume without repeating a push, merge or comment | Medium | A pass killed at any step and restarted repeats no irreversible action; each pass's decisions are recorded. | |
| R10 | Measured lead time | As a product owner, I want to see whether the line is fast enough | High | Lead time, human wait time and the guardrails are computable from recorded state changes. | |
| R11 | Exploratory testing | As a validation engineer, I want to judge the bugs an agent finds | Medium | A run, daily, against a sandbox build of main, ends at its limit and files each bug not already a work item (any state) in `Bug review`. A valid bug goes to `To triage`; a rejected one is Cancelled with its reason, which later runs read. As built, a bug is filed only when two replays of its steps show it, with the replay's picture, and a person's reason for cancelling it that says it is by design or will not be fixed counts as a decision that later runs do not repeat. | |
| R12 | Notify people | As a software engineer, I want to be told when work waits for me, and reminded if it keeps waiting | High | Moving a work item into a state a person must act on assigns it to that person and mentions them in the tracker (the questions and the specification go to the person who made the request, else to the configured owner); a state older than the escalation time (a setting, 4 hours by default) mentions them again. | |
| R13 | Who may approve | As a product owner, I want approval to be a real person's | High | Only a person, not a bot and not the work's author, approves a pull request head; an agent's identity never counts at any gate. | |
| R14 | Bounded spend | As a product owner, I want agent cost capped | Medium | Each work item has a cost budget. Reaching it hands the work item back. | |
| R15 | Independent tasks | As a software engineer, I want a feature's tasks to build and merge in any order | High | The breakdown produces tasks none of which needs another's code on main to be built or tested; a chain of dependent changes is one task. As built, a review checks this before any task is filed, and a specification has at most `max_tasks` (10) tasks. | |

## Out of Scope

- Hosting Kiln as a service, running on several machines, or any multi-user mode.
- Replacing the stations' prompts or the served repository's own checks.
- Reverting a failed deploy: the line stops and a person decides.

## Design

- [`diagrams/flow.puml`](./diagrams/flow.puml): the loops, from ideation to Done. Each box is one pass, which never
  waits for a person; the boxes hand over only through the work item's state.
- [`diagrams/states.puml`](./diagrams/states.puml): the work item's tracker states and the transitions between them.
- [`diagrams/tracker-states.puml`](./diagrams/tracker-states.puml): the same states as they sit in the issue tracker, under
  Linear's state types and Jira's status categories, with the loop or person that acts on each.

Amber is a person, red is a stop or a hand-back, green is the line moving.

In the state diagrams a state is a tracker status (a real state, kept where a person acts, and Done and Cancelled) or a
place that Kiln derives from the work item's records, worktree and pull request. Needs revision is a reason of Handed back,
not a status.

![The flow, from ideation to Done](./diagrams/flow.svg)

![A work item's tracker states](./diagrams/states.svg)

![The states in the issue tracker](./diagrams/tracker-states.svg)

The SVGs are rendered from the sources, which share the Kiln brand's look in `diagrams/kiln.iuml`: run `just diagrams`
(needs `plantuml`) after changing a source.

## Open questions

| ID | Question | Answer | Date Answered |
| -- | -------- | ------ | ------------- |
| Q1 | What are today's lead time and change failure rate, to set the guardrail target against? | Open. `kiln-runtime metrics` produces the baseline from the tracker's history; the live run is the owner's. | |
| Q2 | Is GitLab (merge requests) wanted, and if so in which milestone? | GitHub in milestone 1; GitLab in milestone 2, with Jira. | 2026-12-28 |
| Q3 | Should a failed deploy be reverted by Kiln, or only stop the line with an Urgent fix work item? | Stop the line only. A revert is an irreversible action on main, so a person decides. | 2026-12-28 |
| Q4 | When integration CI fails, is handing back the whole batch acceptable, or must Kiln find the culprit? | Kiln bisects the batch within a limit and hands back the culprits; the other items retry in the next batch. Whole-batch hand-back and a stop only when no culprit is found. | 2026-12-28 |
| Q5 | Are both a specification approval and a plan approval needed, or is one enough? | A specification approval, and a plan approval only for work items that are not tasks of an approved specification (bugs, fixes). A pull request approval for every work item. | 2026-12-28 |
| Q6 | Which environment does exploratory testing run against, and how often? | A sandbox build of main, daily. | 2026-12-28 |
| Q7 | How should dependent tasks work, given that a chain of them takes one batch each? | The breakdown produces independent tasks; a chain of dependent changes is one task (R15). | 2026-12-28 |
| Q8 | What is the escalation time, and which channel carries the notification? | The tracker: assign and mention the person; mention again after 4 hours, a setting. | 2026-12-28 |
| Q9 | Is the mapping of Kiln's states to Linear's state types and Jira's status categories right? | Handed back sits under Triage/Backlog (Jira To Do), not Started. Every other state is as drawn, including Deploy failed under Started / In Progress and Cancelled as Jira's "Won't do" resolution. | 2026-12-28 |

## Reference Links

- `docs/design.md`: Kiln as built.
- [The operator's guide](guide/running.md): setting up and running each loop.
- `docs/diagrams/flow.puml`, `states.puml` and `tracker-states.puml` (and their SVGs): the design diagrams.
