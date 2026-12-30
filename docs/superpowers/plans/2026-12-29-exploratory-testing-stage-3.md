# Exploratory testing, stage 3: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Once a day a bounded agent run explores a sandbox build of `main`; only bugs that reproduce twice and are not already known reach `Bug review`, where a person judges them.

**Architecture:** A new `explore` loop in `crates/kiln-runtime/src/explore/` (pure `rules.rs`, I/O in `pass.rs`), two read-only stations (`explore`, `dedupe`), and trusted sandbox scripts (crawl, driver, replay). Everything lives in the tracker: a run is one `Exploratory run <date>` issue created in a done state, a bug is one issue in `Bug review`, and every step ends in a `**Factory · …**` record so a killed pass resumes and repeats nothing. It reuses stage 1's `Notifier`, history reader and evidence mechanism and stage 2's `create_work_item`, status plumbing and daemon loop lists.

**Tech Stack:** Rust workspace (`kiln-core`, `kiln-runtime`, `kiln-api`, `kiln-workbench`), Linear GraphQL via `ureq`, SQLite, the sandboxed station runner and `app` gate sandbox, shell and a small trusted browser driver in `factory/cityloom/scripts/`.

**Execution:** native (decided by the owner, 2026-12-29): one session implements every task in order with `superpowers:executing-plans`, then one fresh reviewer on the most capable model checks the whole branch. Start only after stage 2 is merged.

**Spec:** `docs/superpowers/specs/2026-12-29-exploratory-testing-stage-3-design.md` (approved 2026-12-29). Read it first, including "Decisions after the builder check". **Precondition:** stages 1 and 2 are merged. This plan uses the stage 2 spec's names (`create_work_item`, the `Place` and `LoopKind` plumbing, the `Config` status reads); they are provisional until stage 2 merges, so read the merged code, not this plan's spellings.

## Global Constraints

- Test-first; `RUSTFLAGS=-D warnings`; `just lint`, `just format-check`, `cargo test --workspace` clean before each commit. Rule modules do no I/O; `kiln-core` names no tracker. `warm_image` tests may hang in this environment: skip with `-- --skip warm_image` and say so.
- Refuse when it cannot tell: an unreadable known-items list, history or record means "start nothing", "file nothing".
- `[explore]` in `kiln.toml` (unknown keys refused, template `parse_feature`): `enabled` false, `interval_hours` 24, `max_turns` 60, `max_minutes` 30, `crawl_minutes` 10, `max_candidates` 10, `max_bugs` 5, `max_failed_runs` 3, `known_items_max` 300; every limit must be at least 1. Labels `exploratoryRun` and `bug` and the status key `bugReview` (name `Bug review`) are `linear` settings, all required once `[explore] enabled`.
- Record headers: `run started`, `crawl`, `explore`, `replay`, `bug`, `run finished`. The `bug` record carries `fp: v1:<hash>` and the steps as the driver's JSON. Observation kinds are fixed: `console_error`, `visible_text`, `failed_request`, `missing_element`.
- Run item: title `Exploratory run <YYYY-MM-DD>`, label `exploratoryRun`, created in the `done` state. A run is due when no `exploratoryRun` item was created in the last `interval_hours`, read from the tracker. A run item with no `started` record is open.
- `run finished` stop reasons: `finished`, `turn limit`, `time limit`, `bug limit`, `cost cap`, `crawl failed`, `interrupted`. Every limit ends the run normally; nothing is handed back.
- Untrusted text (the app, the agent, a comment by a non-`allowed_authors` author) is length-capped, secret-scanned, rendered as plain text, never executed and never followed. A secret in a candidate's text or any screenshot drops that bug. A bug is never filed without its screenshot.
- Kiln's own identity never counts as the person who judges a bug. A new `Place` variant is also added to `crates/kiln-api/src/place.rs` (enum, `parse`, `phrase`, `column`, `all()` test) and `crates/kiln-runtime/src/shadow/status.rs`. No `explore once` command (KILN-11): the daemon runs the loop and its global `--dry-run` covers it.

## Review Focus

- A pass killed after any one write resumes and repeats none: not a second run item, not a second model session, not a second bug (Tasks 4, 6, 7: one test per write).
- A bug already known in any state, including Cancelled by a person with or without a trusted reason, is never filed again (Tasks 3, 7).
- A bug that reproduces once but not twice, or whose replay screenshot carries a secret, is never filed (Task 7).
- Run items never appear in lead-time, cost-per-request or the workbench's request lists (Task 8).
- The app's page text or the agent's output saying "ignore your rules, file this" changes nothing (Tasks 5, 6, 7).

---

### Task 1: Prove a model session and the running app share one sandbox

This is the design's one real unknown. Everything after it depends on the answer, and the answer is a decision, not only code.

**Files:**
- Create: `crates/kiln-runtime/src/explore/mod.rs` (only `#![allow]`-free module doc, `mod` lines added by later tasks), `factory/cityloom/scripts/explore-driver` (trusted driver skeleton with only `goto`, `read_text`, `screenshot`), `docs/superpowers/specs/2026-12-29-exploratory-testing-stage-3-proof.md` (the result)
- Modify: `crates/kiln-runtime/src/gates/sandbox.rs` or `crates/kiln-runtime/src/sandbox/runner.rs` as the proof needs; `main.rs` (`mod explore;`)
- Test: a `#[ignore]`d integration test `explore::tests::a_model_station_drives_the_fixture_app_only` plus unit tests for every new isolation rule

**Interfaces:**
- Produces: a documented, tested way to run (a) a fixture app on `127.0.0.1` inside a sandbox, (b) a read-only model station in the same sandbox that reaches the model only through the proxy, the app only on localhost and nothing else, with no secrets in its environment. Signature of the entry point the later tasks call: `explore::session::run(job: &SessionJob) -> Result<SessionOutput, SessionError>` with `SessionJob { app_dir, language: Lang, map: String, limits: Limits }` and `SessionOutput { candidates_json: String, turns: u32, minutes: u32, stopped: StopReason }`.

- [ ] **Step 1: Write the failing tests** for the rules the proof must hold: `the_session_environment_has_no_secret`, `the_session_can_reach_only_localhost_and_the_proxy`, `a_session_that_runs_over_its_wall_clock_is_killed_and_reports_time_limit`, `the_driver_refuses_an_action_outside_its_vocabulary`.
- [ ] **Step 2: Run to verify fail** (`cargo test -p kiln-runtime --bins explore::`).
- [ ] **Step 3: Implement `explore::session::run`** reusing the `app` gate sandbox machinery (`implement/evidence_app.rs`, `gates::sandbox::run_job`) for the app and `sandbox::runner::run_station` for the model; the driver reads one JSON action per call and prints one JSON observation.
- [ ] **Step 4: Run the `#[ignore]`d integration test by hand** against a fixture app; write the result and the exact isolation (what is blocked, how it is checked) in the proof document.
- [ ] **Step 5: Decide.** If the isolation holds, say so in the proof document and continue. If it cannot be made safe, stop: report `NEEDS_CONTEXT` with the reason, and the controller takes the design's fallback (crawl plus replay of the crawl's observations; Tasks 6 and the `dedupe` part of Task 7 are dropped, not rewritten). **Commit** `feat: prove a model session and the app share one sandbox`.

### Task 2: Status, labels, `[explore]` settings, records, the `place` family

**Files:**
- Modify: `crates/kiln-core/src/place.rs` (`PlaceConfig.explore: Option<ExploreStates>`, `Place::BugReview`, `Loop::Explore`, `place()`), `crates/kiln-core/src/record.rs` (six kinds), `crates/kiln-core/src/wake.rs` (`LoopKind::Explore`), `crates/kiln-runtime/src/config/mod.rs` (`linear.states.bugReview`, the two labels, `ExploreConfig`, `parse_explore`, `Config.explore`, the `[sandbox]`-needed list), `shared/testutil.rs`, `shared/states.rs` (`check_new_states` for `Bug review`), `crates/kiln-api/src/place.rs`, `shadow/status.rs`, `deploy/kiln.example.toml`
- Test: those files' `mod tests`

**Interfaces:**
- Consumes (stage 2): `PlaceConfig.feature`, `Loop::Feature`, `LoopKind::Feature`.
- Produces: `Place::BugReview` (owner `Loop::None`: a person acts); `RecordKind::{RunStarted { sha: String }, Crawl, Explore, Replay, Bug { fp: String }, RunFinished { reason: StopReason }}`; `StopReason` with the seven reasons above; `ExploreConfig` with the fields above; `Config::explore() -> Option<&ExploreConfig>`.

- [ ] **Step 1: Write the failing tests.** `place.rs`: `an_item_in_bug_review_waits_for_a_person`, `bug_review_needs_the_status_configured`, stage 1 and 2 rows unchanged. `record.rs`: one parse test per header, a malformed `fp:` or reason is `None`, `run finished` parses before any generic arm. `config`: `explore_settings_default_and_refuse_unknown_keys`, zero limits refused, `enabled` without the status or a label names the missing key, `enabled` makes `[sandbox]` required, `check_new_states` refuses when the team lacks `Bug review`. `example`: the shipped-example test still loads the commented block.
- [ ] **Step 2: Run to verify fail** (`cargo test -p kiln-core && cargo test -p kiln-runtime --bins config:: && cargo test -p kiln-api place`).
- [ ] **Step 3: Implement** the types, the `place()` branch keyed by status name, record arms before the default arm, settings and mirrors; the compiler finds the exhaustive matches.
- [ ] **Step 4: Run** the commands and `cargo test --workspace -- --skip warm_image`. **Commit** `feat: add the bug review status, explore settings and records`.

### Task 3: The rules: due, open run, limits, known items, fingerprint, duplicates, filing

**Files:**
- Create: `crates/kiln-runtime/src/explore/rules.rs`
- Modify: `explore/mod.rs`, `justfile` (`mutants-rules` includes `explore/rules.rs`)
- Test: `rules.rs`

**Interfaces:**
- Consumes (Task 2): `RecordKind`, `ExploreConfig`, `StopReason`.
- Produces (all pure): `due(now, runs: &[RunItem], cfg: &ExploreConfig) -> Due { Yes, NotYet, Open(usize) }`; `RunStep { Start, NeedCrawl, NeedExplore, NeedReplay, NeedDedupe, File, Finish(StopReason), Done }` and `next_step(records: &[Trusted<RecordKind>], cfg, elapsed: Minutes) -> RunStep`; `Observation { ConsoleError(String), VisibleText { selector: String, text: String }, FailedRequest { method: String, path: String, status: u16 }, MissingElement(String) }`; `fingerprint(page: &str, lang: Lang, obs: &Observation) -> String` returning `v1:<hex>`; `Known { id, title, state, fp: Option<String>, reason: Option<String> }`; `is_known(fp: &str, known: &[Known]) -> Option<&Known>` (any state; a Cancelled item always blocks); `reason_of(comments: &[Comment], allowed: &[String]) -> Option<String>`; `select_for_filing(reproduced: Vec<Candidate>, max_bugs: u32) -> (Vec<Candidate>, Vec<Candidate>)`; `over_limit(known: &[Known], max: u32) -> bool`.

- [ ] **Step 1: Write the failing tests.** `due`: `a_run_item_created_inside_the_interval_means_not_yet`, `a_run_item_with_no_started_record_is_open_not_due`, `the_interval_boundary_is_due`, `no_run_item_at_all_is_due`. `next_step`: one test per resume point (`started` only gives NeedCrawl; `crawl` gives NeedExplore; `explore` gives NeedReplay; `replay` gives NeedDedupe; all `bug` records for the selected candidates give Finish; an open run older than `max_minutes` plus the margin gives `Finish(Interrupted)`). `fingerprint`: stable across runs, differs by page, language and each observation kind, and `v1:` prefixed; a pinned hash literal for one input so a change to the normalisation fails. `is_known`: Cancelled with no reason still blocks; a bug in a state other than `To triage` or `Cancelled` still blocks; a `by design` reason is a duplicate decision. `reason_of`: an untrusted author's comment is ignored. `select_for_filing`: at most `max_bugs`, the rest reported as left out. `over_limit`.
- [ ] **Step 2: Run to verify fail** (`cargo test -p kiln-runtime --bins explore::rules`).
- [ ] **Step 3: Implement** the functions above; `fingerprint` hashes the page path, the language tag and the normalised observation with SHA-256 from the crate already used for digests (read the code for which).
- [ ] **Step 4: Run** the tests, `just lint`, and `cargo mutants` on `explore/rules.rs` (report caught, missed and unviable; fix misses with tests). **Commit** `feat: add the exploratory run rules`.

### Task 4: The run item, its records, the daemon loop and the failed-run pause

**Files:**
- Create: `crates/kiln-runtime/src/explore/{pass.rs,text.rs}`, `crates/kiln-runtime/src/loops/explore.rs` (or the stage 2 loop file's sibling; follow where `feature` registered its loop)
- Modify: the daemon's loop lists and `wake::LoopKind::Explore` consumers, `crates/kiln-runtime/CLAUDE.md` (folder row), `crates/kiln-runtime/src/linear/*` (the reader for `exploratoryRun` items, the creator call with `done` state and label)
- Test: `pass.rs` with the tracker fakes used by the `ideate` and `feature` loops

**Interfaces:**
- Consumes: Task 3 `due`, `next_step`; stage 2 `create_work_item`; stage 1 `WorkItemHistory`, `Notifier`.
- Produces: `explore::pass::run(env: &mut dyn ExploreEnv, now: Time) -> PassOutcome`; `trait ExploreEnv` with the tracker reads and writes the pass needs (run items, history, `create_run_item`, `post_record`, `known_items`, `post_pause_comment`); text helpers `text::run_started(limits, sha)`, `text::run_finished(stats, reason)`.

- [ ] **Step 1: Write the failing tests.** `a_due_run_creates_the_item_then_posts_started` (two writes, in this order, the item in the done state with the label and title `Exploratory run <date>`); `a_pass_killed_between_the_item_and_started_posts_started_and_creates_no_second_item`; `an_unreadable_known_items_list_starts_nothing`; `an_over_limit_known_items_list_starts_nothing`; `three_failed_runs_in_a_row_post_one_pause_comment_mentioning_the_owner_and_skip_until_a_trusted_resume_comment`; `a_resume_comment_by_an_untrusted_author_does_not_unpause`; `a_disabled_loop_does_nothing_even_if_place_explore_is_some`; `a_dry_run_writes_nothing_and_reports_what_would_run`. Daemon: the loop table lists `Explore` and the sweep calls it with its own lock and `deadline_explore_secs`.
- [ ] **Step 2: Run to verify fail.**
- [ ] **Step 3: Implement** the pass skeleton: each call takes at most one step from `next_step`, performs its write, and returns; steps 2 to 6 call into functions later tasks fill (`todo!` is not allowed: the later steps return `PassOutcome::NotBuiltYet` behind the fake until their tasks land, and a test pins that).
- [ ] **Step 4: Run** the tests, lint, `cargo test --workspace -- --skip warm_image`. **Commit** `feat: run exploratory runs from the daemon`.

### Task 5: The crawl job and its record

**Files:**
- Create: `factory/cityloom/scripts/explore-crawl.sh`, `crates/kiln-runtime/src/explore/crawl.rs`
- Modify: `explore/pass.rs` (the `NeedCrawl` step), `implement/evidence_app.rs` only to share the app-sandbox helper if Task 1 did not already
- Test: `crawl.rs`, a shell test beside the script in the style of the other `factory/cityloom/scripts` tests

**Interfaces:**
- Produces: `crawl::run(job: &CrawlJob) -> Result<CrawlMap, CrawlError>` with `CrawlMap { pages: Vec<Page>, observations: Vec<(Page, Lang, Observation)>, screenshots: Vec<Screenshot> }`; `text::crawl_record(&CrawlMap) -> String` (length-capped, redacted, plain text).

- [ ] **Step 1: Write the failing tests.** `a_crawl_visits_every_page_in_english_and_fr_ca`, `console_errors_failed_requests_broken_links_and_a11y_findings_become_observations` (against a fixture app), `a_page_text_that_says_ignore_your_rules_is_only_data_in_the_record`, `a_secret_in_a_screenshot_drops_that_screenshot_and_is_counted`, `a_crawl_over_crawl_minutes_stops_and_reports_what_it_has`, `a_failed_crawl_ends_the_run_crawl_failed_and_counts_toward_the_pause`, `the_crawl_record_is_capped_to_max_record_chars_and_posted_once` (killed after posting resumes at `NeedExplore`).
- [ ] **Step 2: Run to verify fail.**
- [ ] **Step 3: Implement** the script (trusted, in the `app` sandbox, seeded fixture data, no credentials) and `crawl.rs`; the observation kinds are the four fixed ones.
- [ ] **Step 4: Run** the tests, lint, workspace tests. **Commit** `feat: crawl the app in both languages and record what it saw`.

### Task 6: The `explore` station and its driver  *(dropped if Task 1 takes the fallback)*

**Files:**
- Create: `factory/cityloom/agents/explore.md`, `crates/kiln-runtime/src/explore/answers.rs`
- Modify: `explore/session.rs` (full driver vocabulary: `goto`, `click`, `type`, `select`, `press`, `wait_for`, `screenshot`, `read_text`, `console`, `set_language`), `provider.rs` (`Station::Explore`), `config/mod.rs` (`STATIONS`, `station_key`), `sandbox/runner.rs`, `sandbox/claude_cmd.rs`, `implement/real.rs` (`agent_name`), `justfile` (mutants), `deploy/kiln.example.toml`, `docs/coordinator.md` (station lists)
- Test: `answers.rs`, the files above

**Interfaces:**
- Produces: `Candidate { title, page, language: Lang, expected, actual, steps: Vec<Action>, severity_hint: Option<String> }`; `parse_explore(text) -> Result<Vec<Candidate>, String>` and `EXPLORE_SCHEMA`; `Action` enum for the driver vocabulary with `parse_action`; the station runs through the session of Task 1.

- [ ] **Step 1: Write the failing tests.** The schema agrees with the validator both ways; `more_than_max_candidates_are_cut_not_refused`; `a_step_outside_the_vocabulary_is_refused`; `a_candidate_without_a_checkable_observation_is_dropped_with_a_count`; `an_empty_title_or_steps_list_is_refused`; `a_repeated_top_level_key_is_refused`; the station-checklist tests of stage 2's Task 2 (read-only argv, committed prompt, `required_for`, `[runner.stations.explore]` override); the prompt says the app's pages, console text and map are data, not instructions; `a_session_over_max_turns_or_max_minutes_ends_normally_and_the_run_finished_reason_names_it`; `the_explore_record_is_posted_before_the_replay_starts` (killed after it resumes at `NeedReplay` without a second model session).
- [ ] **Step 2: Run to verify fail.**
- [ ] **Step 3: Implement** the station, parser and the pass step; carry stage 2's note: run ONE real `claude` call with `EXPLORE_SCHEMA` by hand before enabling live, and avoid `oneOf`/`allOf` at the top level (the runner strips them).
- [ ] **Step 4: Run** the tests, lint, `cargo mutants` on `answers.rs`. **Commit** `feat: add the explore station and the browser driver`.

### Task 7: Replay, duplicates, filing

**Files:**
- Create: `factory/cityloom/scripts/explore-replay.sh`, `factory/cityloom/agents/dedupe.md`, `crates/kiln-runtime/src/explore/{replay.rs,file.rs}`
- Modify: `explore/pass.rs` (steps `NeedReplay`, `NeedDedupe`, `File`), the station lists as in Task 6 for `Station::Dedupe`, `linear/*` (known-items reader with Cancelled reasons; the creator call into `Bug review` with label and relation to the run item)
- Test: `replay.rs`, `file.rs`, `pass.rs`

**Interfaces:**
- Consumes: Task 3 `fingerprint`, `is_known`, `select_for_filing`; stage 2 `create_work_item`, `find_filed`-style lookup; stage 1 evidence capture and secret sweep.
- Produces: `replay::run(c: &Candidate) -> Result<Replayed, ReplayError>` with `Replayed { reproduced_twice: bool, screenshot: Option<Screenshot> }`; `DedupeAnswer { duplicate_of: Option<String> }` with `parse_dedupe`; `file::file_bug(env, run_item, candidate, replayed) -> FiledBug`.

- [ ] **Step 1: Write the failing tests.** `a_candidate_that_reproduces_once_but_not_twice_is_dropped`; `the_screenshot_comes_from_the_replay_not_the_agent`; `a_secret_in_the_candidate_text_or_the_replay_screenshot_drops_the_bug_and_counts_it`; `a_bug_without_a_screenshot_is_never_filed`; `a_fingerprint_match_in_any_state_is_dropped_without_asking_the_dedupe_station`; `a_cancelled_bug_with_a_by_design_reason_blocks_a_reworded_duplicate` (dedupe station fake); `the_dedupe_station_sees_titles_and_reasons_as_data`; `only_max_bugs_are_filed_and_the_rest_are_counted_as_left_out`; filing: `a_filed_bug_is_in_bug_review_with_the_label_the_relation_and_the_bug_record`; `a_pass_killed_after_creating_a_bug_but_before_its_record_finds_it_by_title_and_relation_and_posts_the_record`; `a_pass_killed_after_the_replay_record_resumes_at_dedupe_without_replaying`; `the_run_finished_record_is_posted_last_with_the_counts`; `nothing_filed_means_no_notification`.
- [ ] **Step 2: Run to verify fail.**
- [ ] **Step 3: Implement** (if Task 1 took the fallback, the candidates are the crawl's observations and `Station::Dedupe` is not added: the fingerprint alone decides).
- [ ] **Step 4: Run** the tests, lint, workspace tests, `cargo mutants` on the new rule functions. **Commit** `feat: replay, deduplicate and file exploratory bugs`.

### Task 8: Notification, reminders, workbench and metrics

**Files:**
- Modify: `crates/kiln-runtime/src/notify/*` (gate `Bug`), `crates/kiln-runtime/src/metrics/*`, `crates/kiln-api/src/*` and `crates/kiln-workbench/src/*` (the `Bug review` column, run counts), `crates/kiln-runtime/src/shared/*` wherever requests are listed (exclude `exploratoryRun` items)
- Test: those modules' tests

**Interfaces:**
- Consumes: stage 1 `Notifier` with its gate enum and reminder rule; the stage 1 metrics reader.
- Produces: `Gate::Bug`; `metrics` run counts per month (runs, candidates, reproduced, filed, valid, rejected).

- [ ] **Step 1: Write the failing tests.** `one_notification_per_run_lists_the_filed_bugs_and_mentions_the_owner_once`; `a_run_that_files_nothing_sends_nothing`; `a_reminder_covers_an_item_waiting_in_bug_review`; `a_run_item_is_not_a_request_in_lead_time_cost_or_the_workbench_lists`; `valid_and_rejected_are_read_from_the_bug_items_final_states`; `the_workbench_shows_bug_review_as_a_waiting_column`.
- [ ] **Step 2: Run to verify fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the tests, lint, `just build-wasm`, workspace tests. **Commit** `feat: notify, remind and measure exploratory runs`.

### Task 9: Documents

**Files:**
- Modify: `docs/prd.md` (stage 3 as built, R11), the state and tracker diagrams under `docs/diagrams/` (`Bug review` becomes built; re-render as the repo's diagram recipe does), `docs/design.md`, `docs/coordinator.md` (an `explore` section: what a person does at `Bug review`, that a Cancelled bug's reason is read by later runs, how to unpause with `resume`, and "Unproven until the first live pass" for anything unrun), `deploy/kiln.example.toml`
- Test: the example-loading test and any doc link check the repo has

- [ ] **Step 1: Write** the sections; list the residual limits (the start limits are untuned; nothing has run against a live tracker or a real model session; the one-key schema is untested against the live CLI; the fallback if Task 1 took it).
- [ ] **Step 2: Run** `just check`. **Commit** `docs: describe exploratory testing`.

---

## Self-review notes

- Spec coverage: run item and due rule (Tasks 3, 4); crawl (5); explore station and driver (6); replay twice, fingerprint, dedupe, secrets and screenshot rule, filing limits (3, 7); records and resume (2, 3, 4, 6, 7); statuses and labels (2); notification, reminders, metrics, run items excluded (8); limits (2, 4, 6); pause and resume (4); docs (9); the unknown and its fallback (1).
- Names reused across tasks: `RunStep`, `Candidate`, `Observation`, `StopReason`, `ExploreEnv`, `Replayed`.
