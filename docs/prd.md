# Kiln: product requirements

- **Status:** draft
- **Owner:** the factory's owner
- **Created:** 2026-12-28
- **Related:** `docs/design.md` describes Kiln as built. This PRD says what Kiln is to do end to end; where the two differ
  (ideation, the pull request walkthrough, exploratory testing), the PRD is the target.

## Objective

Cut the time from an idea to a deployed change, without removing the people who must decide. Agents do the work between the
decisions; people make the decisions.

## Target users

- **Software engineers** approve plans and pull requests, and resolve hand-backs.
- **Product owners** state the idea, answer the agent's questions and approve the specification.
- **Validation engineers** judge whether a bug the agent found in exploratory testing is real.

## Success metrics

| Goal | Metric | Target |
| ---- | ------ | ------ |
| Speed up development | Lead time: from a human's request reaching ideation (or an exploratory testing work item being created) to the work item reaching Done. Median over a month. | < 1 day |
| Show where the time goes | Human wait time: the share of lead time a work item spends in a state waiting for a person (Plan review, PR approval, Handed back, or an unanswered question). Reported beside lead time. | Reported, no target |
| Speed is not bought with quality | Hand-back rate: the share of work items that reach Handed back at least once. | Set after the baseline (Q1) |
| Speed is not bought with quality | Change failure rate: the share of deployed batches that fail the pipeline or the health probe. | Set after the baseline (Q1) |
| No gate is skipped | Merges to main of a pull request head no person approved. | 0 |

## Assumptions

- The product's work is tracked in an issue tracker with states Kiln can read and write (Linear in milestone 1, Jira in
  milestone 2).
- The code host is GitHub. GitLab merge requests are out of scope (Q2).
- The served repository has CI, a deploy pipeline triggered by a merge to main, and a health probe.
- A person is available to answer within the day. Lead time counts their wait, so slow humans slow the line.
- Agents run in sandboxes. A branch written by an agent is untrusted code.

## Milestones

No dates are set yet.

### Milestone 1: End-to-end flow with Linear

Exit: one work item goes from a human's request in ideation to Done on Linear and GitHub, through every gate in
[the flow](./diagrams/flow.puml), and its lead time and human wait time are reported.

### Milestone 2: End-to-end flow with Jira

Exit: the same, on Jira. Needs the tracker to be a configuration choice, which is an open issue in `docs/design.md`.

## Requirements

| ID | Requirement | User story | Importance | Acceptance criteria | Work item |
| -- | ----------- | ---------- | ---------- | ------------------- | --------- |
| R1 | Tracking in issue tracker | As a product owner, I want the work taken from the product's issue tracker | High | Every work item the flow touches is in the tracker; its state matches [the state diagram](./diagrams/states.puml) at every moment. | |
| R2 | Reviewable in Git forge | As a software engineer, I want to review the work as a pull request | High | Every change reaches main only through a pull request that a person approved at its current head. | |
| R3 | End-to-end flow | As a software engineer, I want the work to go from ideation to deploy with the human gates of R5 | High | One work item completes the whole flow with no step done by hand other than the gates. | |
| R4 | Guided walkthrough of the pull request | As a software engineer, I want a guided walkthrough to orient myself in the pull request | Medium | The pull request carries a walkthrough (what changed, in what order to read it, the evidence) before it reaches PR approval. | |
| R5 | Human gates | As a software engineer, I want a person to decide at the points where a wrong decision is costly | High | The flow stops for a person at: specification approval, plan approval, pull request approval, bug validity, and every Handed back item. Nothing moves past a gate until a person acts. | |
| R6 | Bounded loops | As a software engineer, I want every agent loop to end | High | Every loop has a limit. A work item that reaches a limit with findings or failures is Handed back with the reason in a comment, never advanced. | |
| R7 | Safe agent work | As a software engineer, I want agent-written code kept from harming the host or its own tests | High | Agent turns run in a sandbox. A work item is Handed back if the new tests were never red, or if the implementer changed a test file. | |
| R8 | Failure handling | As a software engineer, I want a failed integration or deploy to stop the line and tell me | High | A conflict, a changed head, failing integration tests, or a failed deploy or probe hands back every affected work item and, for a deploy, files a fix work item. | |
| R9 | Recoverable and observable | As a product owner, I want to see where a work item is and have a crashed pass resume without repeating a push, merge or comment | Medium | A pass killed at any step and restarted repeats no irreversible action; each pass's decisions are recorded. | |
| R10 | Measured lead time | As a product owner, I want to see whether the line is fast enough | High | Lead time and human wait time of every work item are computable from recorded state changes. | |
| R11 | Exploratory testing | As a validation engineer, I want to judge the bugs an agent finds | Medium | Each bug the agent reports waits for a person's valid or not-valid; only valid bugs become work items, and rejections are recorded for the next run. | |

## Out of Scope

- A second code host or merge requests (Q2).
- Hosting Kiln as a service, running on several machines, or any multi-user mode.
- Replacing the stations' prompts or the served repository's own checks.
- Rolling back a failed deploy automatically (Q3).
- Finding which work item broke an integration batch; the whole batch is handed back (Q4).

## Design

- [`diagrams/flow.puml`](./diagrams/flow.puml): the loops, from ideation to Done. Each lane is one loop pass, and lanes
  hand over only through the work item's state.
- [`diagrams/states.puml`](./diagrams/states.puml): the work item's tracker states and the transitions between them.

Render with `plantuml -tsvg docs/diagrams/*.puml`.

## Open questions

| ID | Question | Answer | Date Answered |
| -- | -------- | ------ | ------------- |
| Q1 | What are today's lead time, hand-back rate and change failure rate, to set the guardrail targets against? | | |
| Q2 | Is GitLab (merge requests) wanted, and if so in which milestone? The requirements say "pull request" until it is. | | |
| Q3 | Should a failed deploy be reverted by Kiln, or only handed back with a fix work item (the current flow)? | | |
| Q4 | When integration tests fail, is handing back the whole batch acceptable, or must Kiln find the culprit? | | |
| Q5 | Are both a specification approval and a plan approval needed, or is one enough? Each costs human wait time. | | |
| Q6 | Which environment does exploratory testing run against? | | |
| Q7 | Does the PRD replace the target in `docs/design.md`, or does the design change under `docs/superpowers/specs/` first? | | |

## Reference Links

- `docs/design.md`: Kiln as built.
- `docs/coordinator.md`: setting up and running each loop.
- `docs/diagrams/flow.puml`, `docs/diagrams/states.puml`: the design diagrams.
