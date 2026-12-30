# Running the feature loop

The feature loop turns a request into tasks the factory builds. A person writes an issue and puts it in `Ideating`; Kiln asks
what it needs to know, writes a PRD and a specification and has each reviewed, waits for a person to approve the
specification, breaks it into tasks in the intake state, and closes the request when the tasks are closed.

```json
"linear": { "states": { "ideating": "Ideating", "needsAnswers": "Needs answers", "specReview": "Spec review",
                        "specApproved": "Spec approved", "inDelivery": "In delivery", "handedBack": "Handed Back" } }
```

| Status | Whose turn | What to do |
| --- | --- | --- |
| `Ideating` | Kiln's | Put a new request here. Its creator must be a person in `allowed_authors`. |
| `Needs answers` | a person's | Answer the questions in comments, then move the item to `Ideating`. |
| `Spec review` | a person's | Move it to `Spec approved` to approve, or comment what to change and move it to `Ideating`. |
| `Spec approved` | Kiln's | Kiln breaks the specification into tasks, has the breakdown reviewed and files the tasks. |
| `In delivery` | the tasks' | Nothing: the item closes when its tasks are closed. |
| `Handed Back` | a person's | Do what the record says, then move the item to the status it names. |

- **Set-up.** Create the five statuses and `Handed Back` in the team, name them in the factory's
  [`config.json`](../../reference/factory-config.md#configjson), and set `[feature] enabled = true` in `kiln.toml`
  (`deploy/kiln.example.toml` lists the other keys and their defaults). The loop runs stations, so it needs `[runner]` and
  `[sandbox]`, and the [prompts](../../reference/factory-config.md#station-prompts) `feature.md`, `feature-review.md` and
  `breakdown.md`. A pass is refused, saying why, when a status is not configured or the team lacks it, or lacks `Canceled`, in
  which the loop closes a request none of whose tasks was done; no other loop is stopped by that. It is refused too when two
  statuses have one name (the five, the intake and fallback states, `working`, `review`, `done`, `planReview`, `handedBack` and
  the closed states must all differ), and when `kiln.toml` has **no `[notify]` section**: every wait of this loop is a
  person's, and nobody would be told of one. An empty section is enough where every request has a maker who can be told
  (below).
- **Who may make a request.** A person in `allowed_authors` who is not Kiln's own user. An item that Kiln, an app or a bot filed
  starts nothing, whoever moves it to `Ideating`. The trust is on the creator, not on the text: anyone who can edit the issue
  can change its description until the first pass copies it, and what guards against that is that a person reads and approves
  the specification.
- **The dedicated Kiln user is a requirement here too** (see [The delivery line](../delivery-line.md)). Answers, change
  requests, approvals and releases count only from a person in `allowed_authors` who is not Kiln's own user (the owner of the
  Linear key). With a person's own key, that person's answers and moves are taken for Kiln's and ignored.
- **It never approves its own specification.** Only a trusted person's move to `Spec approved`, made after the newest
  specification, does. An item in `Spec approved` without one is left alone, and the pass says so.
- **Comments.** A station reads every comment a trusted person made, including those made before Kiln copied the request, and
  the first 8000 characters of each; the next record says so when one was cut. A comment made or edited while a draft is
  being written holds that draft back, and it is written again with the comment. The request itself is copied into a
  record when the loop first sees it, and an edit to the description after that is not read: comment instead.
- **A comment does not stop the filing.** Once the specification is approved, a comment is read by the next breakdown that is
  written, but tasks are filed from a breakdown that passed its review even if a comment came after it. To stop it, move the
  item out of `Spec approved`.
- **The tasks are exempt from plan approval.** The approval of the specification stands for the plans of its tasks, so
  `[plan] require_approval_from` does not hold them. **The exemption belongs to the task and survives edits to its
  description**: a task that somebody rewrites is still built without its plan being approved. To have a plan approved, make a
  new issue instead.
- **Closing.** When every task is closed the item moves to the done state if at least one was done, else to `Canceled`. A
  duplicate counts as cancelled. While a task is open the item is left alone and the pass lists the open ones.
- **Hand-backs.** An item is handed back when its question rounds (`question_rounds`) or reviews (`review_rounds`) run out,
  when a record or what a station would read is too long, when it is over the [`[budget]`](../budget.md), when a stored
  breakdown can no longer be used, when a task of an earlier specification is in the way of the new ones, and when **three
  steps in a row fail**, whatever the reason (a station's answer that cannot be used, a tracker error, a task that cannot be
  read). A stop of Claude's or of Kiln's own is no failure. The count is kept in Kiln's database (`feature_failures`),
  survives a restart, and starts again after a step that succeeds or a person's release. A fault that lasts three passes and
  touches every item, such as sandboxes that cannot be made halfway through a pass, therefore hands back every item it reaches.
- **Which status releases a hand-back.** The record names it. For three failed steps it is the status the item was in: a move
  to `Ideating` would open an approved specification again, while a trusted person's move to `Spec approved` approves it anew,
  and one to `In delivery` goes on waiting for the tasks. When nobody could be told, it is the status the item waited in
  (below). For every other reason, exhausted review rounds of the breakdown included, it is `Ideating`: comment what to change.
  This departs from the design, which had `Ideating` for all of them. **Move the item directly to the status the record
  names**: one moved by way of `Needs answers` is handed back again.
- **A deleted task** that the `breakdown` record names has no way back: the item cannot be told finished, so it is handed back
  after three passes, and again after each release. Close the request by hand (move it to the done state or `Canceled`).
- **Who is told.** With [`[notify]`](../delivery-line.md#telling-the-person-notify) set, `Needs answers` and `Spec review` wait
  for the person who made the request: their Linear user must be in `allowed_authors` and have an email that leads back to them
  alone. When there is no such person, `owner` is told; with no `owner` either, the item is handed back with `no person
  configured`, and the record names the status to move it to. When who made the request **could not be read**, the pass's
  errors say so; `owner` is told if there is one, and otherwise the item stays where it is until a later reminder pass can read
  it. A hand-back goes to `handback` or `owner`, as any other does.
- **Reminders** follow the rules of [Telling the person](../delivery-line.md#telling-the-person-notify). They also repair a pass
  that was killed: a request that has been in one of the two statuses for ten minutes with no notification is told of then, and
  a hand-back for want of a person that was cut short is finished. The feature pass does both itself, at its end, for
  `Needs answers` and `Spec review`, whether or not the plan loop is on; while the feature loop is configured to run, the plan
  loop's sweep leaves those two to it, so that nobody is told twice. The reminders of `Handed Back`, a request's included, still
  need the plan loop's sweep or `kiln-runtime notify once`.
- **When neither loop reminds.** In two windows nobody is reminded of `Needs answers` and `Spec review`, since the plan loop's
  sweep goes by the configuration and not by whether the feature pass got that far. `kiln-runtime notify once` reminds them
  meanwhile:
  - a feature pass that is refused (a status the team lacks, a sandbox that cannot be made), or that could not list the items of
    one of its statuses, ends before the reminders. The next pass that gets through sends them;
  - the daemon chooses its loops when it starts, but each pass reads `kiln.toml` again. After `[feature]` is enabled, the plan
    loop leaves the two statuses alone at once and the feature loop does not run yet: restart the daemon.
- **Running it.** The daemon runs the loop on its sweep, once per product in the clone of the product's primary repository;
  webhooks do not wake it, so an answer may wait up to `[daemon] sweep_secs`, and it cannot be run on demand. A pass takes one
  step on each of at most `max_per_pass` items, those nearest to delivery first. A lock file `feature-<product>.lock` beside
  the database keeps two passes of a product from running at once ([how the name is made](../products.md#lock-files)), and
  `[daemon] deadline_feature_secs` (default 3600) is its watchdog deadline. The daemon's `--dry-run` covers the loop when
  `enabled` is true: it reads Linear, prints what each item's next step would be, runs no station and writes nothing.
- **On the [workbench](../workbench.md)** an item in `Needs answers` or `Spec review` is among those waiting for you, in the
  pipeline's "Handed back" column with what is asked. The others are under "Other", and a request does not count towards the
  work in progress.

**Not verified live.** The loop has run only against fakes: no real request has gone through it. Watch these in a dry run and in
the first live request: the creator of an issue (`Issue.creator { id app }`); a requester's email
(`user(id: ...) { email active }`; if the query is wrong it is an error in every pass, and the owner is told); the history reads
that tell a person's approval from Kiln's own move; the relations and the search that find a filed task again; that
`claude --json-schema` accepts the three stations' schemas; and Linear's limit on a comment's length against `max_record_chars`.
