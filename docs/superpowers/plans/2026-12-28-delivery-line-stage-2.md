# The delivery line, stage 2: ideation, Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Turn a trusted person's request, made as a tracker issue in `Ideating`, into approved-specification tasks in the delivery line, with a person deciding only the questions and the specification.

**Architecture:** A new `feature` loop in `crates/kiln-runtime/src/feature/` (pure `rules.rs`, I/O in `pass.rs`), three new read-only stations, and a feature `place` family derived from status and `**Factory · …**` records. Everything lives in the tracker; Kiln keeps no state. It reuses stage 1's `Handed Back`, `WorkItemHistory`, `Notifier`, work item creator and plan approval.

**Tech Stack:** Rust workspace (`kiln-core`, `kiln-runtime`, `kiln-api`, `kiln-workbench`), Linear GraphQL via `ureq`, SQLite, the sandboxed station runner.

**Spec:** `docs/superpowers/specs/2026-12-28-delivery-line-stage-2-design.md` (approved 2026-12-28). Read it first. **Precondition:** stage 1 (`docs/superpowers/plans/2026-12-28-delivery-line-stage-1.md`) is merged: this plan uses its names unchanged, listed under each task's Consumes.

## Global Constraints

- Test-first; `RUSTFLAGS=-D warnings`; `just lint`, `just format-check`, `cargo test --workspace` clean before each commit. Rule modules do no I/O; `kiln-core` names no tracker.
- Refuse when it cannot tell: an unreadable creator, history or record means "not trusted", "not approved", "do nothing".
- Defaults (`[feature]` in `kiln.toml`, unknown keys refused, template `parse_ideate`, `crates/kiln-runtime/src/config/mod.rs:821`): `enabled` false, `question_rounds` 3, `review_rounds` 3, `max_per_pass` 3, `max_tasks` 10, `max_record_chars` 30000.
- Statuses are the `linear.states` keys `ideating`, `needsAnswers`, `specReview`, `specApproved`, `inDelivery` (names `Ideating`, `Needs answers`, `Spec review`, `Spec approved`, `In delivery`), all required once `[feature] enabled`. Record headers: `request`, `questions` (round N), `ready`, `prd` (draft N), `spec` (draft N), `prd review` (draft N) k: pass|findings, `spec review` (draft N) k: pass|findings, `breakdown`, `task`.
- A new `Place` variant is also added to `crates/kiln-api/src/place.rs` (enum, `parse`, `phrase`, `column`, `all()` test) and `crates/kiln-runtime/src/shadow/status.rs`. A new `Station` is also added to every list in the station checklist of Task 2.

## Review Focus

- A pass killed after any one write resumes and repeats none (Tasks 3, 4, 5: one test per write).
- An untrusted or unreadable creator, mover or history starts, answers or approves nothing (Tasks 3, 5).
- A task created but whose `task` record is not yet posted is not created twice (Task 5).
- A person's release of a hand-back restarts the question and review counts and is not handed back at once again (Tasks 3, 4).
- A draft over `max_record_chars` is never posted (Task 4); an item with a `request` record moved out of the feature statuses is never triaged as a task (Task 1).
- A red `main` that is not the failed batch's own, or a fix that is not open, or a dispatch holding another pull request, still blocks the merge (Task 8).

---

### Task 1: Statuses, `[feature]` settings, records, the `place` family

**Files:**
- Modify: `crates/kiln-core/src/place.rs` (`PlaceConfig.feature: Option<FeatureStates>`, `Place`, `Loop::Feature`, `place()`), `crates/kiln-core/src/record.rs` (nine kinds), `crates/kiln-runtime/src/config/mod.rs` (`linear.states` reads, `FeatureConfig`, `parse_feature`, `Config.feature`, the two test literals), `crates/kiln-runtime/src/shared/testutil.rs`, `crates/kiln-runtime/src/linear/projects.rs`, `crates/kiln-runtime/src/implement/rules.rs` (test `cfg()`), `crates/kiln-api/src/place.rs`, `crates/kiln-runtime/src/shadow/status.rs`, `deploy/kiln.example.toml`
- Test: those files' `mod tests`

**Interfaces:**
- Consumes (stage 1): `PlaceConfig.handed_back`, `Place::AwaitPlanApproval`, `shared::states::check_new_states`.
- Produces: `FeatureStates { ideating, needs_answers, spec_review, spec_approved, in_delivery: String }`; `Place::{FeatureIdeating, FeatureAwaitAnswers, FeatureAwaitSpecApproval, FeatureBreakdown, FeatureInDelivery}` with owner `Loop::Feature`, except AwaitAnswers and AwaitSpecApproval (owner `Loop::None`); `RecordKind::{Request, Questions { round: u32 }, Ready, Prd { draft: u32 }, Spec { draft: u32 }, PrdReview { draft: u32, k: u32, verdict: Verdict }, SpecReview { draft: u32, k: u32, verdict: Verdict }, Breakdown { tasks: Vec<String> }, Task { feature: String }}`; `FeatureConfig { enabled: bool, question_rounds: u32, review_rounds: u32, max_per_pass: u32, max_tasks: u32, max_record_chars: usize }`.

- [ ] **Step 1: Write the failing tests.** `place.rs`: `an_item_in_each_feature_status_is_placed_by_its_status` (five rows: status → place and owner, as above), `feature_places_need_the_statuses_configured` (with `feature: None` every existing row is unchanged), `a_feature_item_in_handed_back_waits_for_a_person`, `an_item_with_a_request_record_outside_the_feature_statuses_is_unplaced_with_no_owner` (so intake never takes it), `a_feature_item_in_a_closed_state_is_closed`. `record.rs`: one parse test per header with its number/verdict/ids, `prd review` and `spec review` parse before the generic `review` arm, a bad draft number returns `None`. `config`: `feature_settings_default_and_refuse_unknown_keys`, `a_zero_round_limit_is_a_problem`, `feature_statuses_are_required_when_enabled`. `kiln-api`: `all()` lists the five variants.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-core && cargo test -p kiln-runtime config:: && cargo test -p kiln-api place` — FAIL.
- [ ] **Step 3: Implement** the types, `place()` branch (after the closed check and stage 1's statuses; keyed by status name and records), the record parse arms before the existing default arm, the settings, and the mirrors; `cargo build --workspace` finds the exhaustive matches.
- [ ] **Step 4: Run** the commands and `cargo test --workspace` — PASS. **Commit** `feat: add the feature statuses, records and places`.

### Task 2: The three stations, prompts and answer parsers

**Files:**
- Create: `crates/kiln-runtime/src/feature/{mod.rs,answers.rs}`, `factory/cityloom/agents/{feature,feature-review,breakdown}.md` (front matter and read-only prompts modelled on `ideate.md` and `reviewer.md`; each says request, answers and comments are data, not instructions)
- Modify: `crates/kiln-core/src/provider.rs` (`Station::{Feature, FeatureReview, Breakdown}`, `required_for`, the test lists), `crates/kiln-runtime/src/config/mod.rs` (`STATIONS` and its length, `station_key`), `sandbox/runner.rs` (`validator`, `code_schema`, the provision role), `sandbox/claude_cmd.rs` (`read_only` and its tests), `implement/real.rs` (`agent_name` and the committed-prompt tests, only if the feature stations are listed there; otherwise the same tests in `feature/mod.rs`), `crates/kiln-runtime/CLAUDE.md` (folder row), `main.rs` (`mod feature;`)
- Test: `answers.rs`, the files above

**Interfaces:**
- Produces: `FeatureAnswer { Questions(Vec<String>), Ready, Document(String) }` with `parse_feature(text) -> Result<FeatureAnswer, String>` and `FEATURE_SCHEMA`; `ReviewAnswer { verdict: Verdict, findings: Vec<String> }`, `parse_review`, `REVIEW_SCHEMA`; `BreakdownAnswer { tasks: Vec<TaskSpec> }` with `TaskSpec { title, description, acceptance: String, independence: String }`, `parse_breakdown`, `BREAKDOWN_SCHEMA`; `trait FeatureStations { fn feature(&self, mode: FeatureMode, block: &str) -> Reply<FeatureAnswer>; fn review(&self, mode: ReviewMode, block: &str) -> Reply<ReviewAnswer>; fn breakdown(&self, block: &str) -> Reply<BreakdownAnswer>; }` with `FeatureMode { Ask, Prd, Spec, Revise }`, `ReviewMode { Prd, Spec, Breakdown }`; `ClaudeFeatureStations` implementing it through `run_station` (read-only, no bundle).

- [ ] **Step 1: Write the failing tests.** `answers.rs`: each schema agrees with its validator (the pattern at `implement/answers.rs` ~:1069), `a_reply_with_two_of_questions_ready_document_is_refused`, `an_empty_document_is_refused`, `a_repeated_top_level_key_is_refused`, `a_breakdown_task_with_a_blank_title_is_refused`. Station tests (pattern `implement/real/code.rs:539`): `the_feature_stations_are_read_only` (argv of the claude call has no write tools), `every_feature_station_has_a_committed_prompt`. `provider.rs`/`config`: the new stations are in every list; `[runner.stations.feature]` overrides work.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-core provider && cargo test -p kiln-runtime feature:: sandbox:: config::`.
- [ ] **Step 3: Implement** following the compiler through the exhaustive matches (`code_schema` has no wildcard); a `Fake` `FeatureStations` with scripted queues for later tasks goes in `feature/mod.rs` under `#[cfg(test)]`.
- [ ] **Step 4: Run** the commands, `just lint` — PASS. **Commit** `feat: add the feature, feature_review and breakdown stations`.

### Task 3: The pass: request, creator, questions, answers, hand-back and release

**Files:**
- Create: `crates/kiln-runtime/src/feature/{rules.rs,pass.rs,text.rs}` (`rules.rs` pure; add to `mutants-rules` in the `justfile`)
- Modify: `crates/kiln-core/src/tracker.rs` (`WorkItemReader::creator`, `Memory`), `crates/kiln-runtime/src/linear/` (`creator` impl; the issue query gains `creator { id }`), `crates/kiln-runtime/src/feature/mod.rs`, `crates/kiln-runtime/src/intake/pass.rs` (skip an item with a `request` record: one check in the queue filter)
- Test: `rules.rs`, `pass.rs`, `linear/`

**Interfaces:**
- Consumes (stage 1): `WorkItemHistory::history`, `kiln_core::history::{entered_at, last_move_out_of, ActorKind}`, `shared::handback::enter_handed_back`, `Notifier`/`notify::on_wait(env, id, Gate)`, `Gate` (this task adds `Gate::Answers`, `Gate::Spec`).
- Produces: `WorkItemReader::creator(&self, identifier: &str) -> Result<Actor, SourceError>`; in `rules.rs`: `enum Step { Request, Ask { round: u32 }, HandBack(String), WaitForAnswers, Wait, Skip(String) }` (Tasks 4, 5 and 6 add variants) and `fn next_step(f: &FeatureFacts, cfg: &FeatureConfig, trust: &Trust, ideating_since: Option<i64>) -> Step`; `fn answers(comments: &[Comment], questions_at: i64, trust: &Trust) -> Vec<&Comment>`; `fn feature_once(env: &FeatureEnv) -> FeatureReport`; `FeatureEnv { cfg, reader, writer, history, stations: &dyn FeatureStations, store, notifier, now, dry_run }`.

- [ ] **Step 1: Write the failing tests.** `rules.rs`: `an_untrusted_creator_starts_nothing`, `an_unreadable_creator_starts_nothing`, `a_new_request_first_gets_a_request_record`, `questions_over_the_round_limit_hand_the_item_back`, `rounds_are_counted_since_the_last_entry_into_ideating` (a release restarts them, so the item is not handed back at once again), `answers_are_trusted_comments_after_the_newest_questions_record`, `a_move_out_of_needs_answers_by_an_untrusted_or_unknown_actor_changes_nothing`, `an_unreadable_history_changes_nothing`. `pass.rs` (Fake stations, a Recorder writer): `the_first_pass_copies_the_description_into_a_request_record`, `a_description_edit_after_the_request_record_changes_nothing`, `questions_are_posted_then_the_item_moves_to_needs_answers_and_the_person_is_notified` (writes in that order), `a_pass_killed_after_the_questions_record_does_not_ask_again` (and one for the request record, and one for the move), `ready_is_recorded_before_any_draft`, `the_hand_back_uses_the_stage_1_status_and_record`. `intake/pass.rs`: `an_item_with_a_request_record_is_never_triaged`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime feature:: intake::pass linear:: && cargo test -p kiln-core tracker`.
- [ ] **Step 3: Implement.** `next_step` reads only `FeatureFacts { status, records (trusted), comments, creator, ... }`; list the items per feature status with `QueueSource::candidates(team, status)` and read each with `work_item`; at most `max_per_pass` items, one step each.
- [ ] **Step 4: Run** the commands, `just lint`, `just mutants-rules` (feature/rules.rs added) — PASS. **Commit** `feat: start a feature request and ask its questions`.

### Task 4: PRD and specification drafts and reviews

**Files:**
- Modify: `crates/kiln-runtime/src/feature/{rules.rs,pass.rs,text.rs}`
- Test: the same

**Interfaces:**
- Consumes: Task 2's `FeatureStations`, Task 3's `Step`, `FeatureEnv`.
- Produces: `Step` gains `WritePrd`, `ReviewPrd { draft }`, `FixPrd { draft, findings }`, `WriteSpec`, `ReviewSpec { draft }`, `FixSpec { draft, findings }`, `MoveToSpecReview`; `text::{prd_record(draft, body), spec_record(draft, body), review_record(kind, draft, k, verdict, findings)}`; `fn review_count(records, since: Option<i64>, kind, draft) -> u32`.

- [ ] **Step 1: Write the failing tests.** `rules.rs`: `a_ready_item_with_no_prd_writes_one`, `a_prd_with_findings_is_fixed_as_the_next_draft`, `the_review_limit_hands_back_with_the_findings`, `a_passed_prd_leads_to_the_specification`, `a_passed_spec_moves_to_spec_review`, `review_counts_restart_after_a_person_puts_the_item_in_ideating`, `a_change_request_is_the_trusted_comments_after_the_newest_spec_record`. `pass.rs`: `a_draft_over_max_record_chars_is_not_posted_and_hands_the_item_back`, `each_draft_and_review_is_posted_as_it_is_made`, `a_pass_killed_after_a_draft_reviews_that_draft_not_a_new_one`, `a_pass_killed_after_the_last_review_moves_the_item_without_a_new_review`, `the_person_is_notified_when_it_moves_to_spec_review`, `a_revision_revises_the_specification_only`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime feature::`.
- [ ] **Step 3: Implement** the rules and the pass; a record is rendered, length-checked against `max_record_chars`, redacted with the existing helper, re-read, and posted once (the `post_pr_record` pattern).
- [ ] **Step 4: Run** the command, `just lint`, `just mutants-rules` — PASS. **Commit** `feat: write and review the PRD and the specification`.

### Task 5: Approval, breakdown, tasks, the plan-approval exemption

**Files:**
- Modify: `crates/kiln-runtime/src/feature/{rules.rs,pass.rs,text.rs}`, stage 1's `create_fix` and `FixRequest` (rename to `create_work_item`/`WorkItemRequest`, update every caller and fake the compiler finds, `crates/kiln-core/src/tracker.rs` and `crates/kiln-runtime/src/linear/write.rs`), `crates/kiln-runtime/src/intake/plan_approval.rs` (the exemption)
- Test: the same

**Interfaces:**
- Consumes (stage 1): `create_fix`/`FixRequest { team, project_id, state, title, description, related_to, priority }`, `find_filed(related_to, title)`, `plan_approval::decide`.
- Produces: `Step` gains `AwaitApproval`, `Breakdown`, `ReviewBreakdown`, `CreateTasks`, `LinkTasks`, `MoveInDelivery`; `fn approved(events: &[HistoryEvent], spec_record_at: i64, spec_approved: &str, trusted: &dyn Fn(&str) -> bool) -> Approval` (stage 1's `Approval`); `fn check_breakdown(a: &BreakdownAnswer, max_tasks: u32) -> Result<(), String>`; `plan_approval::decide` returns `NotRequired` for a work item with a counting `Task` record.

- [ ] **Step 1: Write the failing tests.** `rules.rs`: `only_a_trusted_persons_move_into_spec_approved_after_the_newest_spec_record_approves`, `a_move_by_an_app_or_unknown_actor_does_not`, `an_unreadable_history_does_not`, `a_move_back_to_ideating_is_a_change_request`, `a_breakdown_of_zero_or_too_many_tasks_is_refused`, `duplicate_or_blank_titles_are_refused`, `a_breakdown_the_review_cannot_make_independent_hands_back`. `pass.rs`: `tasks_are_filed_in_the_intake_state_related_to_the_feature_with_a_task_record_each`, `a_pass_killed_after_two_of_four_tasks_files_the_other_two_once` (uses `find_filed` by title and relation), `a_task_created_but_not_yet_recorded_is_found_and_recorded_not_created_again`, `the_breakdown_record_follows_the_last_task_then_the_item_moves_to_in_delivery`, `a_task_already_in_plan_review_is_moved_back_to_working`. `plan_approval.rs`: `a_work_item_with_a_task_record_needs_no_plan_approval`, `a_task_record_by_an_untrusted_author_does_not_exempt`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime feature:: intake::plan_approval && cargo test -p kiln-core`.
- [ ] **Step 3: Implement.** The independence check is the `feature_review` station in `Breakdown` mode, bounded by `review_rounds`; tasks are filed at normal priority with the feature as `related_to`.
- [ ] **Step 4: Run** the commands, `cargo test --workspace`, `just lint`, `just mutants-rules` — PASS. **Commit** `feat: break an approved specification into tasks that skip plan approval`.

### Task 6: In delivery, closing, notification, the loop's commands, the workbench

**Files:**
- Modify: `crates/kiln-runtime/src/feature/{rules.rs,pass.rs}`, `crates/kiln-runtime/src/loops/` (`feature_pass_once`), `daemon/` (sweep entry, lock `feature.lock`, `[daemon] deadline_feature_secs`), `kiln-core` `wake::LoopKind::Feature` and the places that list every loop kind (`daemon/cmd.rs` `ALL`, its loop table and tests), stage 1's `notify/` (`Gate::Answers` to the requester with the owner as fallback, `Gate::Spec`; reminders and the human-wait figure cover `Needs answers` and `Spec review`), `kiln-api`/`kiln-workbench` (columns), `docs/coordinator.md`, `deploy/kiln.example.toml`
- Test: the same

**Interfaces:**
- Consumes: Task 3's `feature_once`, stage 1's `remind_once`.
- Produces: `Step` gains `Close { done: bool }`; a `Feature` daemon loop (KILN-11: `kiln-runtime` has no per-loop commands; the daemon runs every loop, refuses the loop unless `[feature] enabled`, and its global `--dry-run` covers it).

- [ ] **Step 1: Write the failing tests.** `rules.rs`: `an_in_delivery_item_with_every_task_done_or_cancelled_is_done`, `…every_task_cancelled_is_cancelled`, `…an_open_task_is_left_alone_and_listed`, `a_task_that_cannot_be_read_leaves_the_feature_alone`. `loops/feature.rs` and `daemon/`: `the_feature_loop_is_skipped_when_not_enabled`, `a_dry_run_writes_nothing`, `a_second_pass_while_one_runs_is_skipped_saying_so`, and `daemon/cmd.rs`'s every-loop-kind tests list `Feature`. `notify`: `a_questions_gate_assigns_the_requester_and_falls_back_to_the_owner`, `reminders_cover_needs_answers_and_spec_review`. Workbench: `the_pipeline_shows_feature_items_in_the_waiting_and_handed_back_columns`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime feature:: notify:: daemon:: && cargo test -p kiln-api && cargo test -p kiln-workbench --features test-support`.
- [ ] **Step 3: Implement** (carried from Tasks 1 to 3: remove the `cfg_attr(not(test), expect(dead_code))` on `mod feature;` in `main.rs` and on `Config::feature()` now that the daemon loop calls them; `remind_once` must cover items waiting in `Needs answers` and `Spec review`, so a pass killed between the move and the mention still notifies; `Gate::Answers` and `Gate::Spec` go to the requester with the owner as fallback; stations are stored in attempt rows as `feature`, `featurereview`, `breakdown`; from Task 3's review: the hand-back text names the status to move to (`move this item to {ideating}`), the `Step::WaitForAnswers` resume re-reads the item and returns `moved_meanwhile` if it left Ideating, the no-person hand-back killed after the label or comment but before the move is finished by a later pass, `FeatureEnv.identity` is supplied by the live wiring, and the docs say the dedicated-Kiln-user rule also covers answering and releasing feature requests; from Task 4's review: a station that keeps giving unusable answers (e.g. questions where a document was asked for) is bounded only by `[budget] max_tokens_per_work_item`, which defaults to no cap: require that cap when `[feature]` is enabled, or hand the item back after N consecutive failed station runs, with a test over 50 passes; a pass killed between the move to Spec review and the mention loses the mention until `remind_once` covers Spec review; from Task 4's fix-round review (Minors): `post_once` checks `held` before the new-comment check, so a resumed bounce note or a comment landing between the note and the move ignores that comment (not lost: the next move back includes it); `new_answers` (rules.rs) compares comment ids only, so an EDITED comment is not seen: compare id and body; a comment made before the `request` record is in no block (ask or PRD) and nothing says so; a person is not told a comment over 8000 characters was cut; the too-large hand-back advice can mislead because `max_record_chars` counts characters but the block limit counts bytes; add a test that removing `c.author == cx.kiln` from the bounce note's `held` fails (an untrusted comment starting with the note's words must not suppress the note); Task 5's breakdown block must use `said` and `answer_of`; from Task 5's review: a tracker error on a filed task repeats every pass and starves new requests (`max_per_pass` slots; no station runs so no tokens are spent): hand back after N consecutive failed steps of ANY kind, tracker errors included, or do not count a failed step against `max_per_pass`, with a test over 50 passes; the same for an earlier or old task that cannot be read in `earlier_in_the_way` (feature/pass.rs `read(task)?`/`find(..)?`, e.g. deleted in Linear); `FeatureEnv.creator` must be built with `with_fix_state(intake)` (share the deploy loop's constructor in `loops/mod.rs` and add a wiring test, or have the pass refuse a creator that does not search the intake state; today it is only a doc comment); a trusted comment made after a breakdown draft does not stop filing; a same-tasks revision posts no new `breakdown` record, so nothing in Task 6 may require the record to be newer than the spec; tell the owner that a task's plan-approval exemption survives edits to the task's description; titles in the earlier-task hand-back are tracker text: strip control characters and newlines per title and cap each), then update `docs/coordinator.md` (a section for `feature`), `deploy/kiln.example.toml` (`[feature]` commented), and the folder row in `crates/kiln-runtime/CLAUDE.md`.
- [ ] **Step 4: Run** the commands, `just build-wasm`, `just lint` — PASS. **Commit** `feat: close features, notify their gates and run the loop`.

### Task 7: The feature lead-time figure

**Files:**
- Modify: stage 1's `metrics/{rules.rs,cmd.rs}`, `crates/kiln-api/src/store.rs` (`metrics_months` gains `feature_lead_median_s`, as an idempotent `ALTER` through `pragma_table_info`), `crates/kiln-api/src/overview.rs`, workbench card and `ui/shared/strings.rs` (EN and FR)
- Test: the same

**Interfaces:**
- Consumes (stage 1): `WorkItemFacts`, `MonthFigures`, `months()`.
- Produces: `WorkItemFacts.is_feature: bool` (a `request` record marks it); per-request figures exclude features; `MonthFigures.feature_lead_median_s: i64`.

- [ ] **Step 1: Write the failing tests.** `rules.rs`: `feature_items_are_left_out_of_the_per_request_figures`, `a_features_lead_time_runs_from_the_request_to_its_done`, `a_cancelled_feature_is_left_out`; `store`: `an_old_database_gains_the_column_and_keeps_its_rows`; `view`: `the_card_shows_the_feature_figure_in_both_languages`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime metrics:: && cargo test -p kiln-api && cargo test -p kiln-workbench --features test-support`.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the commands and `just check` — PASS. **Commit** `feat: report a feature's lead time beside the per-request figures`.

---

### Task 8: Let a deploy fix merge over its own batch's red `main`

Closes stage 1's documented gap: after a failed Deploy job the newest Postsubmit run on `main` is red, and `deploy_clear` and integrate step 7.1 both refuse a red `main`, so the fix item cannot merge without a hand step (hand merge, push, or `gh run rerun`). Stage 1 keeps that step and documents it in `docs/coordinator.md` ("A failed deploy").

**Files:**
- Modify: `crates/kiln-runtime/src/merge/plan.rs` (`deploy_clear`, `MergedIssue`), `crates/kiln-runtime/src/merge/integrate.rs` (step 7.1, the "main is red" stop), `crates/kiln-runtime/src/merge/pass.rs` (the dispatch filter), the CI-run type `PostsubmitRun` and its reader in `crates/kiln-runtime/src/git/`, `docs/coordinator.md` ("A failed deploy": replace the hand-step text), `docs/design.md`
- Test: the same modules' `tests`

**Interfaces:**
- Consumes (stage 1, names as built): `merge::plan::of_newest_merge(records, trust)`, the `deploy-fix` record and `deploy::pass::FixState`, `[deploy] file_fix`, the batch's merge sha on its `merged` record.
- Produces: `PostsubmitRun.head_sha: String`; `MergedIssue.deploy_fix: Option<String>` (the open fix's id from the newest trusted `deploy-fix` record of the item's newest merge); a pure rule `merge::plan::red_main_is_its_own_fix(run, merged, open_fix_prs) -> bool` used by BOTH `deploy_clear` and step 7.1 (one function, not two copies).

**The rule (all must hold, else the red `main` blocks as today):** the newest Postsubmit run's `head_sha` equals the failed batch's merge sha; every merged undeployed item is acknowledged with a trusted `deploy-fix` record naming a fix the tracker reports Open (an unreadable fix means no); the dispatch holds only the pull requests of those fixes (every other pull request waits); `[deploy] file_fix` is on. A red run for any other sha, a Done or Canceled fix, a second red run, or an unreadable run blocks.

- [ ] **Step 1: Write the failing tests.** `plan.rs`: `a_red_main_blocks_when_its_head_is_not_the_failed_batch`, `a_red_main_of_the_failed_batch_lets_only_its_open_fix_merge`, `a_red_main_blocks_when_any_merged_item_has_no_open_fix`, `a_done_or_unreadable_fix_does_not_open_the_gate`, `a_dispatch_with_another_pull_request_waits`, `file_fix_off_keeps_the_old_block`; `integrate.rs`: `step_7_1_applies_the_same_rule_as_deploy_clear` (one table of cases run through both); a second red run of the fix itself blocks again.
- [ ] **Step 2: Run** `cargo test -p kiln-runtime merge::` — FAIL.
- [ ] **Step 3: Implement** the rule as one pure function and call it from both places; read `head_sha` where `PostsubmitRun` is built; add the fix id to `MergedIssue`; filter the dispatch. Update the docs.
- [ ] **Step 4: Run** the commands and `just mutants-rules` on `merge/plan.rs` (0 missed on the new function) and `just lint` — PASS. Review it as stage 1's merge-safety tasks were: a reviewer on the most capable model. **Commit** `feat: let a failed batch's open fix merge over its own red main`.

---

## After all tasks

- [ ] Update `docs/prd.md` (the Ideation states and the requirements as built), `docs/diagrams/{states,tracker-states}.puml` (feature statuses real vs derived; run `just diagrams`), and `docs/design.md`.
- [ ] Switch nothing on. A first run is the daemon's `--dry-run` with `[feature] enabled`, then one real request on a test team.
