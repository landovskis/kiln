# Running the exploratory loop

The exploratory loop tries a sandbox build of `main` the way a user would, once a day, and files each bug it can show twice
that is not already known in `Bug review`, where a person judges it. It fixes nothing: a bug a person finds valid is an ordinary
work item from `To triage` on.

```json
"linear": { "states": { "bugReview": "Bug review" }, "labels": { "exploratoryRun": "exploratoryRun", "bug": "bug" } }
```

| Status | Whose turn | What to do |
| --- | --- | --- |
| `Bug review` | a person's | Judge the bug: move it to `To triage` when it is real, or to `Cancelled` with the reason as a comment. |

- **Set-up.** Create `Bug review` in the team and the two labels, name them in the factory's
  [`config.json`](../../reference/factory-config.md#configjson), and set `[explore] enabled = true` in `kiln.toml`
  (`deploy/kiln.example.toml` lists the other keys and their defaults). The loop runs stations and the app, so it needs
  `[runner]`, `[sandbox]` and `[implement.gate_sandbox]`, and the [prompts](../../reference/factory-config.md#station-prompts)
  `explore.md` and `dedupe.md`. A pass is refused, saying why, when a status or label is not configured, the team lacks
  `Bug review`, `Bug review` has the name of another status, or `kiln.toml` has **no `[notify]` section**: every bug waits for a
  person, and nobody would be told of one.
- **The station's timeout must cover the session.** The driver ends a session at `max_minutes`, but the station's own timeout
  (`[runner] timeout_seconds`, or `[runner.stations.explore]`) kills it wherever it is, and nothing is written when it does, so
  the next pass would start another. A pass is refused when that timeout is shorter than `max_minutes` (30 minutes: 1800
  seconds); allow a few minutes more for the app to build inside the session.
- **A run is a work item.** Kiln makes `Exploratory run <date>` in the done state with the label `exploratoryRun`, and writes
  everything it does to it as `**Factory · …**` records: started, crawl, explore, replay, dedupe, one `bug` record for each bug
  it filed, finished. A pass that is killed continues at the first step with no record, so nothing is crawled, explored,
  replayed or filed twice. A run is due when none was made in the last `interval_hours`; the tracker says so, not Kiln's
  database. A run item is no request: it is in no lead time, no cost view and no list of the workbench, and no loop works it.
- **What a run does.** It crawls every page of the app in English and fr-CA, with the seeded fixtures and no real data
  (`crawl_minutes`); a read-only station with a fixed vocabulary of browser actions explores from the crawl's map
  (`max_turns`, `max_minutes`) and proposes at most `max_candidates` bugs, each an exact list of actions; a trusted script
  replays each in a fresh sandbox, twice, with no model, and keeps only what shows both times, with the picture of the replay; a
  fingerprint of the page, the language and what was seen, and a read-only `dedupe` station, drop what is already known; at
  most `max_bugs` are filed, one a pass. A bug is never filed without a picture, nor when a secret is found in its text or its
  picture, and the run's end counts what was left out.
- **What is known.** Every `bug` item of the team in any state, `Cancelled` included, newest first, at most
  `known_items_max`; with more, or when they cannot be read, no run starts. A cancelled bug's reason is read from the comments
  of people in `allowed_authors`: a bug whose reason says it is by design, or will not be fixed, is taken for a repeat of that
  decision. A bug moved to any other state stays known too.
- **A bug item** holds, in code blocks (the exploring model's words are data, and make no link, image or mention), the page and
  language, what was expected, what happened and the steps, and the picture the replay took, which is published on the
  evidence branch under the run's folder. It is related to its run and carries the label, and a `bug` record with the
  fingerprint and the steps as the driver reads them. A bug is filed in the first project of the product's team that is not
  paused (the run item has none), and in none when there is none, which a person then places.
- **Who is told.** Once per run, on the run item, before its end is posted: the configured `owner` is assigned the run item when
  it has no assignee and mentioned, with the filed bugs listed. A run that files nothing says nothing. A bug waiting in
  `Bug review` is reminded like any other wait ([Telling the person](../delivery-line.md#telling-the-person-notify)), and a bug
  is never handed back, whoever is or is not named: with no `owner` nobody is told, and the [workbench](../workbench.md) is
  where it shows.
- **Judging.** Only a person moves a bug; Kiln never does. Move it to `To triage` and it is an ordinary work item (triage, a
  plan, and a person's approval of the plan, as it is no task of an approved specification), or to `Cancelled` and put the
  reason in a comment, which later runs read. Moves back into `Bug review` leave it waiting.
- **When a run fails.** A crawl that fails, or a run left open for longer than `interval_hours` (the daemon was down, or a step
  fails on every sweep), ends the run and counts. A run takes one step a sweep, so a full one takes an hour or more. A station
  refused for the work item's token cap ends the run `cost cap`, which is normal and counts for nothing. After `max_failed_runs` in a row the loop pauses itself and comments on the latest run item, mentioning the owner:
  comment `resume` there, as a person in `allowed_authors`, to go on. A run that stops at a limit (turns, time, bugs) is
  normal and counts for nothing.
- **Running it.** The daemon runs the loop on its sweep, once per product in the clone of its primary repository; webhooks do not
  wake it and it cannot be run on demand. A pass takes one step. A lock file `explore-<product>.lock` beside the database keeps two
  passes of a product from running at once ([how the name is made](../products.md#lock-files)), and
  `[daemon] deadline_explore_secs` is its watchdog deadline. The daemon's `--dry-run` covers it when `enabled` is true: it
  reads Linear, says what the next step would be, and builds, crawls and writes nothing.
- **On the [workbench](../workbench.md)** a bug in `Bug review` is among those waiting for you ("Judge"), in the pipeline's
  "Handed back" column. [`kiln-runtime metrics`](../metrics.md) adds, for each month, the runs that finished, their
  candidates, those reproduced and those filed, and the bugs filed that month that were judged valid (out of `Bug review`)
  or rejected (`Cancelled`).

**Unproven until the first live run.** Nothing here has run against a real tracker or a real model session, and
`[explore] enabled` should stay false until the owner has run the check in
`docs/superpowers/specs/2026-12-29-exploratory-testing-stage-3-proof.md` by hand: that the exploring session reaches the
provider and the app and nothing else, and that the driver's browser starts in the real image. The crawl, replay and serve
scripts have been syntax-checked and tested in their parts, not run against the app. The starting limits (a day, 60 turns, 30
minutes, 10 candidates, 5 bugs, 3 failed runs, 300 known items) are guesses to tune on the first runs; the one-key schema of
the stations' answers has not met the live `claude` command; publishing the pictures needs the GitHub App's token script; and
Linear's fields for the run and bug items (labels, relations, the creator of a comment) are unchecked against the live API.
