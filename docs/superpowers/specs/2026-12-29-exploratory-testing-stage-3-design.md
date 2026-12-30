# Stage 3: exploratory testing, from a daily run to bugs a person judges

Status: approved by the owner, 2026-12-30, including every `[call]` below (the starting limits stay to be tuned on the first live run). Implements Milestone 1, stage 3 of `docs/prd.md` (R5's bug gate, R6, R9, R11, R12; Q6). Builds on stage 1 (`2026-12-28-delivery-line-stage-1-design.md`, merged) and on stage 2 (`2026-12-28-delivery-line-stage-2-design.md`), which must land first: this design uses stage 1's `Notifier`, history reader and hand-back parts, and stage 2's `create_work_item` creator, status settings and `Place` plumbing. Marks like `[call]` are choices I made where the PRD is silent.

## Intent

Once a day an agent tries the product the way a user would, and the bugs it finds reach a person who judges each one. Exit (from the PRD): one run's bugs are judged. A person's time is the scarce resource, so the design spends effort to keep false and repeated bugs from ever reaching `Bug review`.

## Goals, non-goals, anti-goals

- Goals: a daily bounded run against a sandbox build of `main` (R11, Q6); every bug filed once, with steps, a screenshot and expected versus actual; a bug that does not reproduce, or that is already a work item in any state, is never filed; a person's rejection reason is read by later runs; every limit stops the run normally and visibly (R6); a pass killed at any write resumes and repeats none (R9); the person is told (R12).
- Non-goals: testing a branch before merge (the pull request's own gates do that); running against the live site or any real data; fixing a bug (a valid bug is an ordinary work item in `To triage`); Jira and GitLab (milestone 2); a scoring or ranking of bugs; changing the product's own test suite.
- Anti-goals: a bug in `Bug review` that Kiln could not reproduce; two work items for one bug; the run reading or writing anything outside its sandbox build; the agent's text or the app's pages carrying an instruction Kiln follows; a run without a limit; a person's rejection ignored by the next run.

## Approaches

1. **A free-roaming agent.** One station drives a browser and files what it believes is a bug. Most exploratory; noisiest; runs vary a lot.
2. **A fixed crawl, no agent.** Kiln visits every page in English and fr-CA and records console errors, failed requests, broken links and accessibility findings. Deterministic and cheap; cannot find a bug that needs a sequence of actions.
3. **Crawl, then agent, then replay (chosen).** The crawl maps the app and records what it saw; an agent explores from that map within limits and proposes candidate bugs, each as an exact list of driver actions; a trusted script replays each candidate in a fresh sandbox and drops what does not reproduce; a read-only station and a fingerprint check drop duplicates. Only reproduced, new bugs reach `Bug review`.

## The model: everything in the tracker (decided)

As stages 1 and 2: Kiln keeps no state of its own. A run is one tracker issue; each bug is one tracker issue; everything Kiln writes is a `**Factory · …**` comment.

- **The run item** (the PRD's "exploratory testing work item"): created by Kiln with the title `Exploratory run <YYYY-MM-DD>` and the label `exploratoryRun` (a setting), in the `done` state `[call]`, because no other loop reads Done items and a run needs no status of its own; it is "moved to Done" by being created there, with records for its life: `**Factory · run started**` (limits, the build's `main` sha), `**Factory · run finished**` (turns and minutes used, candidates, reproduced, filed, left out, and why it stopped: `finished`, `turn limit`, `time limit`, `bug limit`, `crawl failed`). A run is **due** when no `exploratoryRun` item was created in the last `interval_hours` (default 24) `[call]`; the label and the title are read from the tracker, not from Kiln's database. A run with a `started` record and no `finished` record is **open**: the next pass resumes at its step (below), it does not start a second run. An open run older than `max_minutes` plus a margin is closed with `finished: interrupted`.
- **A bug item:** created in the new `Bug review` status (the `linear.states` key `bugReview`, name `Bug review`, required once `[explore] enabled`), related to the run item, with the label `bug` (a setting), the normal-priority default, and the description Kiln writes: the steps, expected, actual, the page and language, the build's sha. Its `**Factory · bug**` record carries the **fingerprint** (below) and the steps as the driver's JSON, so a later run can replay it. The screenshots are attached through the evidence mechanism (stage 1's evidence capture files, scanned for secrets, size-capped) `[builder]`.
- **The human gate** (R5, R11): a person moves the item from `Bug review` to `To triage` (valid) or to `Cancelled` with the reason as a comment. Kiln does not decide validity and does nothing on either move except: a Cancelled bug's reason is read by later runs, and a valid bug is an ordinary work item (triage, a plan and its plan approval, since a bug is not a task of an approved specification; R5/Q5). A bug never moves by itself.
- **Place:** an item in `Bug review` is waiting for a person (a new `Place` variant, and the workbench's waiting column); a run item is not a place a person acts at.

## The run

One pass at most one step of one run, each step ending in a record, so a killed pass repeats none of them:

1. **Due, no open run:** Kiln creates the run item and posts `run started`. If the known-items read below fails, nothing starts (fail closed).
2. **Crawl:** a trusted job in the sandbox that builds and serves `main` (stage 1's `app` gate machinery, `capture-app.sh`'s successor `explore-crawl.sh`) visits every page of the app in English and fr-CA, with no real data (the seeded fixtures), and hands back, as data only, a map of pages and actions and the observations: console errors, failed requests, broken links, accessibility findings, pages that redirect when cold, screenshots. It has its own time limit. The observations are posted as one `**Factory · crawl**` record (length-capped, redacted). A crawl that fails ends the run `crawl failed` and counts toward `max_failed_runs` (3 `[call]`: the owner is notified once and the loop pauses itself until a person moves the latest run item's label).
3. **Explore:** the `explore` station (read-only agent, a model session) is given the map, the observations, the **known items** (below) and a **driver** to act on the running app: a small trusted program with a fixed vocabulary (`goto`, `click`, `type`, `select`, `press`, `wait_for`, `screenshot`, `read_text`, `console`, `set_language`), driven through Bash. It cannot run arbitrary code against the app, reach any network beyond the app and the model proxy, or see any secret: the app is a build of `main` with fixture data and no credentials. It ends at `max_turns` (60 `[call]`) or `max_minutes` (30 `[call]`) of wall clock, whichever is first. It returns JSON: candidates, each `{title, page, language, expected, actual, steps: [driver actions], severity_hint}`. At most `max_candidates` (10 `[call]`) are taken.
4. **Replay:** for each candidate, a trusted job in a **fresh** sandbox build replays the steps with the driver, no model; the candidate reproduces when the same observation (the `actual`'s checkable form: a console error text, a visible text, a failed request, an element missing) appears. It runs twice `[call]`; both must reproduce. The screenshots come from the replay, not from the agent.
5. **Duplicates:** (a) a **fingerprint** (a hash of the page path, the language and the normalized observation) is compared to every `bug` record in the team, in any state, including Cancelled; (b) the read-only `dedupe` station, given the title list of all known bugs (open and Cancelled with their reasons), may reject a reworded duplicate and says which item it matches. A rejected-by-person bug whose reason says "by design" or "won't fix" is a duplicate of that decision, not a new bug.
6. **File:** at most `max_bugs` (5 `[call]`) reproduced new bugs are created in `Bug review`, found again by title and relation to the run item (as stage 2's tasks), each followed straight by its `bug` record; the person is notified (below); `run finished` is posted last.

A run's cost is the stations' normal sandboxed runs, so stage 1's per-work-item cost cap applies with the run item as the work item. Reaching it ends the run `cost cap` (no hand-back: a run is not a deliverable).

**Known items** (what stops repeats and honours rejections): every `bug`-labelled item in the team in any state (identifier, title, state, fingerprint, and for Cancelled ones the person's reason: the trusted comments after the move), newest first, at most `known_items_max` (300 `[call]`); and every open work item's title and state for the duplicate station. An unreadable or over-limit list ends the run before it starts. A reason is read only when its author is in `allowed_authors`.

## Limits and cost

- Settings, a new `[explore]` section in `kiln.toml` (unknown keys refused, as `[ideate]` and `[feature]`): `enabled` (default off), `interval_hours` 24, `max_turns` 60, `max_minutes` 30, `crawl_minutes` 10, `max_candidates` 10, `max_bugs` 5, `max_failed_runs` 3, `known_items_max` 300. The labels `exploratoryRun` and `bug` and the status `bugReview` are `linear` settings (all required once enabled).
- Every wait and loop ends (R6): turns, wall clock, the crawl, candidates, bugs, the replay (twice, each with a timeout), the known-items read. A limit ends the run normally and says so in `run finished`; it hands nothing back.
- The daemon runs the loop on its sweep when enabled, with its own lock and deadline (`deadline_explore_secs`), like ideate and the stage 2 feature loop. There is no `explore once` command (KILN-11): the daemon is the only way; its global `--dry-run` covers it (a dry run builds and crawls nothing and writes nothing; it reports whether a run is due and what it would read).

## Security

- The app under test is a build of `main`, which is merged code, but it is still run only in a sandbox with no network except the model proxy and the app itself, no secrets, fixture data, and the same limits as an evidence capture. The agent's session and the replay are separate sandboxes.
- Everything the app or the agent returns is untrusted text: it is length-capped, secret-scanned (the existing sweep: a secret found drops that file, and a bug whose text carries one is not filed), rendered into a comment as plain text, never executed, never followed as an instruction, never turned into a link Kiln visits. A candidate's steps are data for the fixed-vocabulary driver, not code.
- Kiln's own identity never counts as the person who judges a bug; a bug moved by an untrusted or unknown actor changes nothing. (Kiln only reads these moves, for the feedback and for the metrics below; the existing triage already refuses untrusted work.)

## Notification

Stage 1's `Notifier` gains the gate `Bug`: one notification per run (assign the configured owner or per-gate person, mention them once, listing the filed bugs), not one per bug. Its reminders and the human-wait measure cover `Bug review`. A run that files nothing sends nothing.

## Metrics

Stage 1's `metrics` gains, beside the lead-time figures, the run's own counts per month, read from the `run finished` records: runs, candidates, reproduced, filed, and, from the bug items' final states, valid (moved to `To triage` or beyond) and rejected (Cancelled), so the exit ("one run's bugs are judged") is visible and the noise rate is known. Bug items stay out of the per-request figures only if they have no `request` record; they are ordinary work items from `To triage` on `[call]`.

## Decisions after the builder check (my calls, 2026-12-29)

1. **Run items stay out of the delivery figures.** Stage 1's metrics and the workbench's per-request views leave out any item with the label `exploratoryRun`; the run item is the work item for the cost cap (the cap is keyed by the tracker identifier, so no new plumbing); a test per reader.
2. **The first task proves the combination, and the later tasks depend on it.** Task 1 of the plan shows a model session and the running app in one sandbox under the isolation above, with a fixture app. If it cannot be done safely the builder reports `NEEDS_CONTEXT`; the fallback in "Left to the builder" is then taken (crawl plus replay of the crawl's observations, no `explore` or `dedupe` station), and the plan's explore and dedupe tasks are dropped, not rewritten.
3. **The fingerprint is versioned.** The observation kinds are fixed now: `console_error` (text), `visible_text` (selector and text), `failed_request` (method, path pattern, status), `missing_element` (selector). The `bug` record carries `fp: v1:<hash>`; a later version keeps matching `v1` records by computing both.
4. **Statuses are created by the owner, not by Kiln.** The settings check refuses the pass when the team lacks `Bug review` (stage 1's check). A bug moved to any state other than `To triage` or `Cancelled` is left alone and still blocks its fingerprint. A Cancelled bug always blocks its fingerprint (the safe direction); its reason is read only from trusted comments, and no trusted reason means the reason is empty and the duplicate station is told so.
5. **A secret anywhere drops the bug.** If the secret scan finds one in a candidate's text or in any of its screenshots, the bug is not filed (and the run's record counts it); a bug is never filed without its screenshot.
6. **Two more records, so a resume repeats no model work:** `**Factory · explore**` (the candidates, as the station returned them, length-capped) and `**Factory · replay**` (each candidate's verdict). A pass killed in explore, replay or dedupe resumes from the newest of these.
7. **A run item with no `started` record is open:** the next pass posts `started` and resumes. The due rule counts it as the day's run.
8. **The pause after `max_failed_runs` failed runs in a row** is a plain comment on the latest run item mentioning the configured owner (no new `Notifier` gate), and the loop skips until a trusted person posts a comment `resume` on that item.
9. **Stage 2 names are provisional** until stage 2 merges; the plan uses the stage 2 spec's names and the builder reads the merged code.

## Where it goes in the code

- `crates/kiln-core`: `Place` gains `BugReview` and `Loop::Explore`; new record kinds; the mirrors in `kiln-api/src/place.rs` and the workbench's waiting column.
- `crates/kiln-runtime/src/explore/`: `rules.rs` (pure: due, the open-run step, the limits, the known-items filter, the fingerprint, the duplicate decision, the filing selection; added to `mutants-rules`), `pass.rs` (the I/O), `text.rs` (the records and descriptions), `config.rs`; `loops/explore.rs`; a row in the folder table of `crates/kiln-runtime/CLAUDE.md`; `wake::LoopKind::Explore` and the daemon's loop table.
- Two stations: `explore` and `dedupe` (prompts in `factory/cityloom/agents/`, JSON parsers, the station checklist stage 2's Task 2 sets out); trusted scripts in `factory/cityloom/scripts/`: `explore-crawl.sh`, `explore-replay.sh`, and the driver.
- `linear`: the creator files into `Bug review` with the label and relation (stage 2's `create_work_item`); a reader for the team's bug items with their cancel reasons.

## Build order

1. The status, labels, `[explore]` settings, record kinds and the `Place` family.
2. The due rule, the run item and its records, the open-run step, the known-items read (all pure rules plus the pass skeleton with fakes).
3. The crawl job and its record.
4. The driver, the `explore` station and its parser.
5. The replay, the fingerprint, the `dedupe` station and the filing, with the killed-pass tests.
6. Notification, reminders, workbench, metrics counts.
7. Docs and diagrams.

## Documents to update

`docs/prd.md` (the stage, R11 as built), the state and tracker diagrams (`Bug review` becomes built), `docs/design.md`, `docs/coordinator.md` (a section for `explore`, including what a person does at `Bug review` and that a Cancelled bug's reason is read by later runs), `deploy/kiln.example.toml`.

## Left to the builder

The driver's exact vocabulary and JSON shapes; how a candidate's `actual` becomes a checkable observation; the crawl's exact traversal; how the model station and the running app share a sandbox (the one real unknown: the existing `app` gate sandbox runs a trusted script, and existing model stations run with the proxy and no app; Task 3 or 4 must show the two together under the isolation above, and if it cannot be done safely the fallback is the crawl plus the replay of crawl-found observations only, with the explore station dropped from the first version); how screenshots reach the item; the prompts; the order of checks inside a step.

## How it is checked

Rules by unit tests and mutation; the pass by fakes like the other loops, with a pass killed after each write resuming without repeating one; the stations by prompt and parser tests; the driver and the replay by a fixture app. A first live run is the daemon's `--dry-run` with `[explore] enabled`, then one real run on a test team, then a person judges its bugs.

## Calls made while writing

Signed off by the owner on 2026-12-30: all of them stand as written.

Carried from stage 2 into the build: `linear.states.bugReview` joins the check that status names must all differ (stage 2 added it for its five statuses), and the new `[explore]` station overrides are added to the runner's station list.

Every `[call]` above, in short: the run item is created in `Done`; the due rule reads the tracker; 24 hours, 60 turns, 30 minutes, 10 candidates, 5 bugs, 3 failed runs and 300 known items are starting limits to tune on the first live run; replay twice; one notification per run; failed-run pause after three; a "by design" rejection counts as a duplicate decision; bug items count in the per-request figures from `To triage` on; no hand-back for a run (a run is not a deliverable).
