# The delivery line, stage 1: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add plan approval, a PR walkthrough, bisecting of a red batch, hand-back as a board status, a fix work item after a failed deploy, reminders, lead-time metrics and a per-work-item cost cap to Kiln's built delivery line.

**Architecture:** Each change is a delta to the loop that owns it (approach 1 of the spec). New tracker abilities are new traits in `kiln-core` (`WorkItemHistory`, `Notifier`), implemented for Linear in `kiln-runtime`; decisions are pure functions in rule files; adapters call them. `place` stays the one function that says where a work item is.

**Tech Stack:** Rust workspace (`kiln-core`, `kiln-runtime`, `kiln-api`, `kiln-workbench` with Leptos), SQLite via rusqlite, Linear GraphQL through `ureq`, the proxy's JSON usage file.

**Spec:** `docs/superpowers/specs/2026-12-28-delivery-line-stage-1-design.md` (approved 2026-12-28, then corrected while planning: see "Spec corrections" below). Read it first; this plan says what the spec leaves open.

## Spec corrections made while planning

The code differs from what the approved spec assumed in these places. The spec file now says the right thing; the owner should confirm them when reviewing this plan.

- A red batch records **no** stop today; the no-culprit stop is new behaviour.
- A failed deploy has no stop record: the merge loop's `deploy_clear` already refuses to dispatch while a merged work item has the `deployFailed` label, and a person clears it by removing the label (not `merge clear`). The deploy hand-back already moves the work item to `working`. The 120-minute deploy window exists as `WINDOW_SECONDS` and becomes a setting.
- `[plan] require_approval` is `[plan] require_approval_from` (a time), and the implement loop re-checks approval before it creates a worktree, because a pass killed between posting a plan and moving the work item would otherwise build an unapproved plan.
- The fix work item goes in the intake state; `create_in_triage` files into the Triage state, which intake reads only when nothing is ready.
- The workbench never reaches the tracker, so `metrics` stores its monthly figures in a table the card reads.
- The cost cap is read through the `Sandbox` trait.

## Global Constraints

- Test-first for every change; `RUSTFLAGS=-D warnings`; `just lint`, `just format-check` and `cargo test -p <crate>` clean before each commit.
- Refuse when it cannot tell: an unreadable history means "not approved", "no reminder", "left out of metrics"; an unreadable token count refuses to start a station.
- `kiln-core` names no tracker and no code host. Rule modules in `kiln-runtime` do no I/O.
- New records keep the `**Factory · …**` header shape. Unknown keys in every new settings section are refused (template: `parse_ideate`, `crates/kiln-runtime/src/config/mod.rs:821`).
- A new `Place` variant must also be added to `crates/kiln-api/src/place.rs` (enum, `parse`, `phrase`, `column`, and the exhaustive `all()` test) and to `crates/kiln-runtime/src/shadow/status.rs` (`place_phrase`).
- Defaults: `bisect_max_runs` 3; `[deploy] timeout_minutes` 120; `[notify] escalate_after_hours` 4, `escalate_max_reminders` 3; status names `Plan Review` and `Handed Back` (builder may rename, settings carry the names).
- Both new statuses are optional in `config.json` (`linear.states.planReview`, `linear.states.handedBack`); absent means that feature is off and behaviour is exactly today's.

## Review Focus

- A pass killed between posting a plan and moving the work item to `Plan Review` must not leave a buildable unapproved plan (Task 5 pins it).
- A history that is truncated or unreadable must read as "not approved", never as a shorter list (Tasks 2, 5, 9).
- A person who moves a work item out of `Handed Back` without removing its label must not leave it held forever (Task 3).
- A bisect must end: a lone red item is the culprit, the run limit stops the search, and a head that changed between halves drops out (Task 7).
- The fix work item must be filed once however many passes see the failure, and a Cancelled or deleted fix must leave the batch for a person (Task 8).

---

### Task 1: The two statuses in settings and `place`

**Files:**
- Modify: `crates/kiln-core/src/place.rs` (`PlaceConfig`, `Place`, `place()` step 1-2, tests), `crates/kiln-runtime/src/config/mod.rs` (`StateNames` :138, the `linear.states` reads near :1475, the `PlaceConfig` literal :1631), `crates/kiln-runtime/src/shared/testutil.rs:44`, `crates/kiln-runtime/src/linear/projects.rs:70`, `crates/kiln-runtime/src/implement/rules.rs:194` (test `cfg()`), `crates/kiln-runtime/src/shadow/status.rs`, `crates/kiln-api/src/place.rs`
- Create: `crates/kiln-runtime/src/shared/states.rs`
- Test: the same files' `mod tests`

**Interfaces:**
- Produces: `PlaceConfig { …, plan_review: Option<String>, handed_back: Option<String> }`; `Place::AwaitPlanApproval` (owner `Loop::None`); `shared::states::check_new_states(states: &dyn TeamStates, team: &str, place: &PlaceConfig) -> Result<(), String>`.

- [ ] **Step 1: Write the failing tests**
  - `place.rs`: rows `a_work_item_in_plan_review_awaits_approval` (`state == plan_review` gives `(Place::AwaitPlanApproval, Loop::None)`), `a_work_item_in_handed_back_waits_for_a_person` (gives `WaitingForPerson`), `a_wait_label_still_waits_in_working` (unchanged), `closed_beats_handed_back`; with both fields `None` every existing row is unchanged.
  - `config/mod.rs`: `the_new_states_are_optional_and_read_when_present`; `a_blank_new_state_is_a_problem`.
  - `shared/states.rs`: `a_configured_state_the_team_lacks_is_refused_naming_its_key` (message contains `linear.states.planReview`), `unset_states_are_not_checked`.
  - `kiln-api/src/place.rs`: the `all()` test lists `AwaitPlanApproval`; `PlaceName::parse("AwaitPlanApproval")` round-trips; its column is the waiting column.
- [ ] **Step 2: Run to verify they fail** — `cargo test -p kiln-core place:: && cargo test -p kiln-runtime config:: shared::states && cargo test -p kiln-api place` — FAIL (fields and variant missing).
- [ ] **Step 3: Implement** the fields (all five `PlaceConfig` literals), the variant, `place()` handling (a configured status holds step 2 like a wait label, after the closed check), the config reads, the two `kiln-api`/`shadow` mirrors, and `check_new_states` (one `state_exists` call per set key).
- [ ] **Step 4: Run** the three commands above, then `cargo build --workspace` (exhaustive matches) — PASS.
- [ ] **Step 5: Commit** — `git add -A crates && git commit -m "feat: add the Plan Review and Handed Back statuses to place and settings"`.

### Task 2: `WorkItemHistory`

**Files:**
- Create: `crates/kiln-core/src/history.rs` (types and pure rules), `crates/kiln-runtime/src/linear/history.rs`
- Modify: `crates/kiln-core/src/lib.rs`, `crates/kiln-core/src/tracker.rs` (trait, `Tracker` supertrait list and blanket bound, the `Memory` fake)
- Test: `history.rs`, `linear/history.rs` (with `crate::shared::testutil::serve`)

**Interfaces:**
- Produces, in `kiln_core::history`: `Actor { id: String, kind: ActorKind }`, `ActorKind { Person, Bot, App, Unknown }`; `Change { State { from: Option<String>, to: String }, LabelAdded(String), LabelRemoved(String) }`; `HistoryEvent { at: i64 /* ms */, actor: Actor, change: Change }`; `fn last_move_out_of<'a>(ev: &'a [HistoryEvent], state: &str) -> Option<&'a HistoryEvent>`; `fn entered_at(ev: &[HistoryEvent], state: &str) -> Option<i64>` (latest entry into `state`); `fn time_in_states(ev: &[HistoryEvent], states: &[&str], until: i64) -> i64` (ms); `fn label_time(ev: &[HistoryEvent], labels: &[&str], until: i64) -> i64`.
- Produces, in `tracker.rs`: `trait WorkItemHistory { fn history(&self, identifier: &str) -> Result<Vec<HistoryEvent>, SourceError>; }` — complete, oldest first, or an error; `LinearClient` implements it.

- [ ] **Step 1: Verify Linear's schema first.** The repo queries no history today. Using the Linear MCP (`QueryIssueActivity`, `SearchDocumentation`) or the GraphQL docs, confirm the `Issue.history` connection, the node fields for `createdAt`, the actor, from/to state and added/removed labels, and how a bot or app actor is told from a person. Write the confirmed field names, and what could not be confirmed, in a doc comment at the top of `linear/history.rs`. If a person cannot be told from an app, `ActorKind::Unknown` and refuse.
- [ ] **Step 2: Write the failing tests.** Pure rules: `last_move_out_of_finds_the_latest_exit`, `a_move_back_in_after_the_exit_is_not_an_exit`, `entered_at_is_the_latest_entry`, `time_in_states_sums_stays_and_counts_an_open_stay_until_now`, `label_time_counts_add_to_remove`. Linear: `history_reads_every_page` (fake server returns two pages; assert both pages' events, oldest first), `a_repeated_cursor_is_an_error`, `a_failed_page_is_an_error_not_a_short_list`, `an_unknown_actor_kind_is_unknown_not_person`. `tracker.rs`: `Memory` still satisfies `&dyn Tracker`.
- [ ] **Step 3: Run to verify fail** — `cargo test -p kiln-core history && cargo test -p kiln-runtime linear::history`.
- [ ] **Step 4: Implement** the types, the four rules, the trait (added to `Tracker` and its blanket bound; give `Memory` an empty history), and `impl WorkItemHistory for LinearClient` with the paged query copied from `list_team_work_items` (`next_cursor`, `PAGE`).
- [ ] **Step 5: Run** both commands plus `cargo build --workspace` — PASS; **commit** `feat: read a work item's state and label history`.

### Task 3: Hand-back as a status

**Files:**
- Create: `crates/kiln-runtime/src/shared/handback.rs`
- Modify: `crates/kiln-runtime/src/intake/pass.rs` (`write_hand_back` :170), `crates/kiln-runtime/src/implement/pass.rs` (`hand_back` :724), `crates/kiln-runtime/src/merge/pass.rs` (`hand_back_body` :298), `crates/kiln-runtime/src/shared/mod.rs`; the release step in `intake/pass.rs` (`plan_once`)
- Test: `shared/handback.rs`; the existing tests of the three call sites

**Interfaces:**
- Consumes: Task 1's `PlaceConfig.handed_back`; Task 2's `WorkItemHistory` and `last_move_out_of`.
- Produces: `fn enter_handed_back(writer: &dyn WorkItemWriter, place: &PlaceConfig, id: &str) -> Result<(), String>` (no-op when the status is unset); `fn labels_to_clear(events: &[HistoryEvent], labels_now: &[String], wait_labels: &[String], handed_back: &str, trusted: &dyn Fn(&str) -> bool) -> Vec<String>`.

- [ ] **Step 1: Write the failing tests.** `shared/handback.rs`: `enter_sets_the_state_when_configured`, `enter_does_nothing_when_unset`, `labels_to_clear_names_wait_labels_when_a_trusted_person_moved_it_out`, `labels_to_clear_is_empty_while_it_is_still_in_handed_back`, `labels_to_clear_is_empty_when_the_mover_is_not_trusted`, `labels_to_clear_is_empty_when_history_has_no_entry_into_handed_back`. Call sites: each existing hand-back test gains the expected `state Handed Back` write **after** the label and comment (intake: `needs_review_labels_and_posts_a_handed_back_comment_and_does_not_move` at `intake/pass.rs:1191` becomes "…and moves it to Handed Back"; implement `World` writes; merge `red_hands_back_every_included_pr_with_the_integration_pr_line`). New: `a_hand_back_with_the_status_unset_writes_exactly_what_it_did`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime shared::handback intake::pass implement::pass merge::pass`.
- [ ] **Step 3: Implement** both functions; call `enter_handed_back` last in the three central hand-back functions (the deploy loop is not changed). In `plan_once`, before listing, read items in the working/intake/review states that carry a wait label, and for each call `history` and `labels_to_clear`, then `remove_label` each; an unreadable history changes nothing and notes it.
- [ ] **Step 4: Run** the command, then `cargo test -p kiln-runtime` — PASS.
- [ ] **Step 5: Commit** `feat: a hand-back moves the work item to Handed Back`.

### Task 4: `Notifier`, settings and reminders

**Files:**
- Create: `crates/kiln-runtime/src/notify/{mod.rs,rules.rs,config.rs}`, `crates/kiln-runtime/src/linear/notify.rs`
- Modify: `crates/kiln-core/src/tracker.rs` (trait, `Memory`), `crates/kiln-core/src/record.rs` (`Reminder { state: String }`, header `reminder`), `crates/kiln-runtime/src/config/mod.rs` (`Config.notify`, `parse_notify`, `load`, the two test literals), `crates/kiln-runtime/src/main.rs` (`mod notify;`, `USAGE`, `run()` arm `notify once`), `deploy/kiln.example.toml`, `CLAUDE.md` of the runtime (folder table row), `justfile` (`mutants-rules` list gets `notify/rules.rs`)
- Test: `notify/rules.rs`, `notify/config.rs`, `linear/notify.rs`

**Interfaces:**
- Consumes: Task 2 (`history`, `entered_at`).
- Produces: `trait Notifier { fn assign_if_unassigned(&self, id: &str, person_email: &str) -> Result<Assignee, SourceError>; fn mention(&self, id: &str, person_email: &str, text: &str) -> Result<(), SourceError>; }` with `Assignee { Assigned, AlreadyAssignedTo { email: String } }`; `NotifyConfig { owner: Option<String>, plan: Option<String>, pull: Option<String>, handback: Option<String>, escalate_after_hours: u32, escalate_max_reminders: u32 }` with `fn person_for(&self, gate: Gate) -> Option<&str>`; `enum Gate { Plan, Pull, HandBack }`; `fn reminder_due(entered_at: i64, now: i64, period_hours: u32, max: u32, sent_since_entry: u32) -> bool` (ms inputs); `fn on_wait(env: &NotifyEnv, id: &str, gate: Gate) -> Result<(), String>`; `fn remind_once(env: &NotifyEnv) -> NotifyReport`.

- [ ] **Step 1: Write the failing tests.** `rules.rs`: `no_reminder_before_the_period`, `one_reminder_at_the_period`, `none_after_the_maximum`, `the_next_is_due_one_period_after_the_last` (parameterise by `sent_since_entry`); `config.rs`: `defaults_are_four_hours_and_three_reminders`, `an_unknown_key_is_refused`, `a_per_gate_person_overrides_the_owner`; `record.rs`: `a_reminder_record_parses_with_its_state`; `linear/notify.rs` (fake server): `an_unassigned_item_is_assigned`, `an_assigned_item_is_kept_and_reported`, `an_unknown_email_is_an_error`, `a_mention_posts_a_comment_naming_the_person`; `notify/mod.rs`: `on_wait_assigns_and_mentions`, `on_wait_with_no_person_hands_the_item_back_with_reason_no_person_configured`, `remind_once_skips_an_item_whose_history_is_unreadable`, `remind_once_posts_one_reminder_record_per_period`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-core record && cargo test -p kiln-runtime notify:: linear::notify config::`.
- [ ] **Step 3: Implement.** The Linear calls: `users(filter: {email: {eq: $email}})` to resolve, `issueUpdate(input: {assigneeId})` through the existing `update`; the mention is a comment using Linear's mention syntax confirmed in Task 2's check (if it cannot be confirmed, refuse). `on_wait` is called right after each move into a waiting status: by the three hand-back functions of Task 3 (`Gate::HandBack`), by Task 5 (`Gate::Plan`) and by Task 6 (`Gate::Pull`), so Task 3 adds the call when this task lands (build Task 4 before wiring it, or leave the call out of Task 3 and add it here); `remind_once` posts `**Factory · reminder** (<state>)` records and is wired as `kiln-runtime notify once` and into the daemon sweep the way `plan` is (`loops/work.rs:187`).
- [ ] **Step 4: Run** the commands and `just lint` — PASS. **Commit** `feat: notify the person a work item waits for, and remind them`.

### Task 5: Plan approval

**Files:**
- Create: `crates/kiln-runtime/src/intake/plan_approval.rs` (pure rule; add to `mutants-rules`)
- Modify: `crates/kiln-runtime/src/config/mod.rs` (`PlanConfig` :348, `parse_plan` :804), `crates/kiln-runtime/src/intake/pass.rs` (`post_plan` ~:353), `crates/kiln-runtime/src/implement/pass.rs` (`act_inner` :653, the `CreateWorkspace` arm) and `implement/pass/tests.rs` (`World` gets history), `deploy/kiln.example.toml`
- Test: `plan_approval.rs`; `intake/pass.rs` tests; `implement/pass/tests/prepare.rs`

**Interfaces:**
- Consumes: Tasks 1, 2, 4.
- Produces: `PlanConfig { enabled: bool, require_approval_from: Option<i64> /* ms */ }`; `fn decide(plan_at: i64, require_from: Option<i64>, events: &[HistoryEvent], plan_review: &str, working: &str, trusted: &dyn Fn(&str) -> bool) -> Approval`; `enum Approval { NotRequired, Approved { by: String }, Waiting, Unreadable(String) }`.

- [ ] **Step 1: Write the failing tests.** `plan_approval.rs`: `a_plan_older_than_the_switch_needs_no_approval`, `no_switch_means_not_required`, `a_trusted_person_moving_it_out_of_plan_review_approves`, `an_untrusted_or_bot_mover_does_not_approve`, `a_move_before_the_plan_was_posted_does_not_approve`, `no_move_out_means_waiting`, `a_trusted_person_who_is_the_work_items_creator_may_approve`. `config`: `require_approval_from_parses_an_rfc3339_utc_time`, `a_bad_time_is_a_problem`. `intake/pass.rs`: `a_posted_plan_moves_the_item_to_plan_review_when_required` (writes: `comment …`, `state Plan Review`, then `notify`), `before_the_switch_the_writes_are_unchanged` (the existing `a_valid_plan_is_checked_and_posted_with_the_exact_record_text` stays as is), `a_pass_killed_after_the_plan_leaves_the_move_to_the_implement_gate`. `implement/pass/tests/prepare.rs`: `an_unapproved_new_plan_is_not_built_and_moves_to_plan_review` (assert no `worktree` write), `an_approved_plan_is_built`, `an_unreadable_history_builds_nothing_and_says_so`, `an_old_plan_is_built_without_approval`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime intake::plan_approval intake::pass implement::pass::tests::prepare config::`.
- [ ] **Step 3: Implement** the rule and parse; in `post_plan`, after `post_comment` succeeds and the plan is at or after `require_approval_from` and `plan_review` is set, `set_state(plan_review)` then `notify::on_wait(.., Gate::Plan)`; in `act_inner`, before `CreateWorkspace`, read the history and `decide`: `NotRequired`/`Approved` continue, `Waiting` moves to Plan Review and ends `Next::End` with a note, `Unreadable` ends `End::Failed` with the reason.
- [ ] **Step 4: Run** the command and `cargo test -p kiln-runtime` — PASS. **Commit** `feat: hold a new plan for a person's approval`.

### Task 6: The walkthrough

**Files:**
- Create: `factory/cityloom/agents/walkthrough.md` (front matter and a read-only prompt modelled on `reviewer.md`: output one JSON object `{ "walkthrough": "<markdown>" }`)
- Modify: `crates/kiln-core/src/provider.rs` (`Station::Walkthrough`, `required_for`, the test lists :156-166), `crates/kiln-core/src/record.rs` (`Walkthrough { sha }`), `crates/kiln-runtime/src/config/mod.rs` (`STATIONS` :418 and its length, `station_key` :432), `implement/answers.rs` (`WALKTHROUGH_SCHEMA`, `parse_walkthrough`, the schema/validator agreement test), `implement/real.rs` (`agent_name` :316, the prompt tests :749/:771, `ImplementStations::walkthrough`), `implement/pass.rs` (trait method, `Publisher::post_pr_comment`, `COUNTERS`), `implement/pass/to_review.rs` (`ready`), `implement/gh.rs`, `implement/text.rs` (`walkthrough_record`), `implement/rules.rs` (`walkthrough_at`), `sandbox/runner.rs` (`validator` :311, `code_schema` :331, provision role :508), `sandbox/claude_cmd.rs` (`read_only` :107 and its tests), `implement/pass/tests.rs` (`World`)
- Test: those files' modules; `implement/pass/tests/review_move.rs`

**Interfaces:**
- Produces: `fn walkthrough_record(sha: &str) -> String` (`**Factory · walkthrough** \`<sha>\``); `fn walkthrough_at(facts: &IssueFacts, trust: &Trust, head: &str) -> bool`; `struct WalkthroughAnswer { walkthrough: String }`; `ImplementStations::walkthrough(&self, brief: &Brief, k: u32) -> Reply<WalkthroughAnswer>`; `Publisher::post_pr_comment(&self, pr: u64, body: &str) -> Result<(), String>`.

- [ ] **Step 1: Write the failing tests.** `record.rs`: `a_walkthrough_record_parses_with_its_sha`. `rules.rs`: `walkthrough_at_is_true_only_for_the_head_it_names`, `a_stale_walkthrough_does_not_count`, `an_untrusted_author_does_not_count`. `answers.rs`: `the_walkthrough_schema_agrees_with_its_validator`, `an_empty_walkthrough_is_refused`. `real.rs`: `every_station_has_a_committed_prompt` includes `walkthrough`. `claude_cmd.rs`: the tool-list test shows the walkthrough station read-only. `review_move.rs`: `a_prepared_pr_gets_a_walkthrough_before_it_moves_to_review` (writes: `…`, `pr comment <walkthrough>`, `comment **Factory · walkthrough** \`H1\``, then `state In Review`), `an_existing_walkthrough_at_the_head_is_not_written_again`, `a_new_head_gets_a_new_walkthrough`, `a_walkthrough_refused_after_the_round_limit_hands_back` (uses the existing `ask` rounds).
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-core && cargo test -p kiln-runtime implement:: sandbox:: config::`.
- [ ] **Step 3: Implement.** Follow the station checklist in the order of the Files list (the compiler finds the exhaustive matches). In `ready`, after `step_zero` and the product owner and before `set_state(review)`: if `!walkthrough_at` run the station (read-only sandbox, no bundle), post the PR comment, then the record (re-read before posting, like `post_pr_record`); then `set_state(review)` and `notify::on_wait(.., Gate::Pull)`.
- [ ] **Step 4: Run** the commands, `just lint`, and with `CITYLOOM_ROOT` unset confirm the prompt tests that need it skip — PASS. **Commit** `feat: write a guided walkthrough on the pull request`.

### Task 7: Bisect a red batch

**Files:**
- Create: `crates/kiln-runtime/src/merge/bisect.rs` (pure; add to `mutants-rules`)
- Modify: `crates/kiln-runtime/src/merge/pass.rs` (`handle`, the `Progress::Red` arm :816; `dispatch` :605), `crates/kiln-runtime/src/store/mod.rs` (table `merge_bisects`, ALTER-free: `CREATE TABLE IF NOT EXISTS` in `Store::open`), `crates/kiln-runtime/src/config/mod.rs` (`MergeConfig.bisect_max_runs`, `parse_merge`), `deploy/kiln.example.toml`, `docs/coordinator.md` (merge section)
- Test: `bisect.rs`; `merge/pass.rs` tests (`World`, line 1265)

**Interfaces:**
- Consumes: `Progress::Red(Red { included, left_out, .. })`, `ApprovedPr { number, head, issue, login }`, `decide_dispatch`, `Store::{open_stop, record_stop}`.
- Produces: `struct BisectState { origin_pr: u64, runs_spent: u32, pending: Vec<Vec<u64>> /* groups of PR numbers still to try */, culprits: Vec<u64> }`; `enum BisectStep { Dispatch(Vec<u64>), Done { culprits: Vec<u64> }, GiveUp }`; `fn start(red_prs: &[u64], origin_pr: u64) -> BisectState` (a red batch of one is `Done` at once); `fn on_red(s: BisectState, group: &[u64], max_runs: u32) -> (BisectState, BisectStep)`; `fn on_green(s: BisectState, group: &[u64], max_runs: u32) -> (BisectState, BisectStep)`; `Store::{bisect_state(&self) -> Result<Option<BisectState>, StoreError>, save_bisect(&self, &BisectState), clear_bisect(&self)}`.

- [ ] **Step 1: Write the failing tests.** `bisect.rs`: `a_red_batch_of_one_is_its_own_culprit_and_costs_no_run`, `a_red_batch_of_four_splits_into_two_halves`, `a_green_half_is_merged_and_the_other_is_tried_next`, `a_red_half_is_split_again_until_one_remains`, `the_run_limit_gives_up_with_every_item_left`, `runs_are_counted_across_the_whole_search`, `a_state_round_trips_through_json`. `pass.rs`: `a_red_batch_is_split_not_handed_back` (after the red, `store.bisect_state()` is `Some`, no hand-back writes, no stop), `the_next_pass_dispatches_only_the_first_half` (assert the dispatched list), `a_half_waits_for_the_previous_deploy` (the existing `the_dispatch_waits_while_the_deploy_is_not_clear` condition applies), `a_lone_red_item_is_handed_back_without_a_stop`, `giving_up_hands_back_the_rest_and_records_a_stop` (`store.open_stop()` is `Some`), `a_head_that_changed_between_halves_drops_out_of_the_half`, `a_lost_database_rebuilds_nothing_and_hands_back_as_today`. `config`: `bisect_max_runs_defaults_to_three_and_must_be_positive`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime merge::`.
- [ ] **Step 3: Implement** `bisect.rs`; halves are the first and second half of the PR numbers by ascending number. In the `Red` arm: with a state, call `on_red`; without, `start`; persist; `Dispatch(group)` restricts the approved list passed to `decide_dispatch` on the next pass (a group member that is no longer approved is dropped); `Done` hands back the culprits (reason: the CI failure) with no stop; `GiveUp` hands back what remains and records the stop. A green merge calls `on_green` and moves the others on. `clear_bisect` when `Done`/`GiveUp`.
- [ ] **Step 4: Run** `cargo test -p kiln-runtime merge::` add `merge/bisect.rs` to the `-f` list of `mutants-rules` in the `justfile`, run `just mutants-rules` — no surviving mutant in it; **commit** `feat: bisect a red batch to find the item that breaks CI`.

### Task 8: The deploy window, the fix work item, closing the batch

**Files:**
- Modify: `crates/kiln-core/src/tracker.rs` (`WorkItemCreator::create_fix`, `Memory`), `crates/kiln-runtime/src/linear/write.rs` (`create_in` :302, `create_fix`, `relate_bug` loop), `crates/kiln-runtime/src/deploy/rules.rs` (`WINDOW_SECONDS` becomes a parameter of `judge`), `crates/kiln-runtime/src/deploy/pass.rs` (`Writes` gets `creator`, `Action::FileFix`, `Action::CloseWithFix`), `deploy/tasks.rs`, `crates/kiln-core/src/record.rs` (`DeployFix { fix: String }`), `crates/kiln-runtime/src/config/mod.rs` (`DeployConfig.timeout_minutes`, `parse_deploy`), `loops/mod.rs` (`deploy_pass_once` wiring), the other `WorkItemCreator` implementors (`implement/cmd.rs:767`, `implement/pass/tests.rs:462`)
- Test: `deploy/rules.rs`, `deploy/pass.rs`, `linear/write.rs`

**Interfaces:**
- Produces: `struct FixRequest<'a> { team: &'a str, project_id: &'a str, state: &'a str, title: &'a str, description: &'a str, related_to: &'a [String], priority: u8 }` and `WorkItemCreator::create_fix(&self, req: &FixRequest) -> Result<String, SourceError>` (relates the new item to every `related_to`, sets `priority`); `fn judge(m: &MergeFacts, now: i64, window_secs: i64) -> DeployVerdict`; `RecordKind::DeployFix { fix }`; `Action::FileFix { batch: Vec<String>, merge_sha: String }`, `Action::CloseWithFix { identifier: String, fix: String }`.

- [ ] **Step 1: Write the failing tests.** `rules.rs`: the existing `a_run_still_going_is_pending_until_120_minutes_then_timed_out` is parameterised by the window; add `the_window_is_what_the_setting_says`. `write.rs` (fake server): `create_fix_sends_priority_1_and_the_intake_state`, `create_fix_relates_to_each_work_item`, `a_failed_relation_names_the_new_item`. `pass.rs`: `a_failed_deploy_files_one_urgent_fix_and_records_it` (existing writes `label`, `post … handed back (deploy)`, `state In Progress`, then `create fix`, then a `**Factory · deploy-fix**` comment on each item), `the_fix_is_filed_once_across_passes` (uses `find_filed` by title and relation), `a_done_fix_closes_the_batch` (`state Done`, feasible label removed, worktree removed), `a_cancelled_or_missing_fix_leaves_the_batch_for_a_person_and_says_which`, `an_unreadable_fix_state_waits`. `config`: `timeout_minutes_defaults_to_120`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime deploy:: linear::write config::`.
- [ ] **Step 3: Implement.** Derive the fix title from the merge sha and the first work item; the description lists the batch and the failure reasons (redacted by the existing helper). `FileFix` is planned when a group is handed back this pass and no `DeployFix` record exists on its items; `CloseWithFix` when an item has `DeployFix` and the fix is Done in the tracker (read its state with the existing issue reader).
- [ ] **Step 4: Run** the commands, `just mutants-rules` (deploy/rules.rs) — PASS. **Commit** `feat: file an Urgent fix after a failed deploy and close the batch when it is done`.

### Task 9: `kiln-runtime metrics` and the card

**Files:**
- Create: `crates/kiln-runtime/src/metrics/{mod.rs,rules.rs,cmd.rs}` (`rules.rs` pure, added to `mutants-rules`), `crates/kiln-workbench/src/ui/overview/` additions per the Recently Completed card pattern
- Modify: `crates/kiln-runtime/src/main.rs` (`mod metrics;`, `USAGE`, `run()`), runtime `CLAUDE.md` folder table, `crates/kiln-api/src/store.rs` (`metrics_months`), `crates/kiln-api/src/overview.rs` (`MetricsRow`, `Overview.metrics` with `#[serde(default)]`), `crates/kiln-workbench/src/server/reader.rs` (`metrics_months`), `server/views/overview.rs`, `ui/shared/strings.rs`, `docs/coordinator.md`
- Test: `rules.rs`, `cmd.rs`, reader and view tests

**Interfaces:**
- Consumes: Task 2 (`history`, `time_in_states`, `label_time`), `TeamLister`, the existing issue reads.
- Produces: `struct WorkItemFacts { created_at: i64, done_at: Option<i64>, cancelled: bool, history: Option<Vec<HistoryEvent>>, is_bug: bool, related_to: Vec<String> }`; `struct MonthFigures { month: String, requests: u32, lead_median_s: i64, lead_p90_s: i64, human_wait_share: f64, change_failure_rate: f64, hand_backs: u32, hand_back_reasons: Vec<(String, u32)>, left_out: u32 }`; `fn months(items: &[WorkItemFacts], batches: &[BatchFacts], cfg: &MetricsCfg) -> Vec<MonthFigures>`; `metrics_months` table (`repo TEXT, month TEXT, json TEXT, computed_at INTEGER`, primary key `(repo, month)`); `Reader::metrics_months(&self, repos: &[String]) -> Result<Vec<MonthFigures>, ReadError>`.

- [ ] **Step 1: Write the failing tests.** `rules.rs`: `lead_time_runs_from_creation_to_the_last_done`, `a_cancelled_item_is_left_out`, `a_reopened_item_counts_to_its_last_done`, `human_wait_is_time_in_plan_review_in_review_and_handed_back`, `past_work_uses_in_review_and_label_time`, `an_item_with_no_history_is_left_out_and_counted`, `change_failure_counts_a_failed_batch_a_fix_item_and_a_valid_bug_within_seven_days`, `a_bug_after_seven_days_does_not_count`, `a_cancelled_bug_does_not_count`, `the_median_and_p90_of_a_month`. `cmd.rs`: `metrics_prints_a_table_and_writes_the_months`, `an_empty_team_prints_no_work_items`. Workbench: `reader`: `metrics_months_reads_what_the_command_wrote` and `a_missing_table_reads_as_empty`; `views/overview`: `the_overview_carries_the_metrics_rows`; `view.rs`: `the_metrics_card_shows_lead_time_and_says_how_many_were_left_out` (and the hostile-text test extended); `kiln-api`: round trip and `an_overview_without_metrics_parses_as_empty`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime metrics:: && cargo test -p kiln-api && cargo test -p kiln-workbench --features test-support`.
- [ ] **Step 3: Implement** the pure rules first, then `cmd.rs` (`kiln-runtime metrics --config <kiln.toml> [--root <repo>]`, hand-parsed like `daemon::cmd::parse`; exit 0 finished, 1 error, 2 refused/usage; reads the tracker only, writes only `metrics_months`), then the card using the "Recently Completed" files as the template. The bug label name is `linear.labels.bug` (optional; absent means no valid-bug signal).
- [ ] **Step 4: Run** the commands, `just build-wasm`, `just lint` — PASS. Run the command against the real team with `--dry-run`-equivalent reading only, and record the Q1 baseline in `docs/prd.md` once the owner has seen it. **Commit** `feat: report lead time, human wait and change failure from tracker history`.

### Task 10: The cost cap

**Files:**
- Modify: `crates/kiln-runtime/src/proxy/usage.rs` (`File.work_items`, `Usage::add`, `Usage::work_item_total`), `crates/kiln-runtime/src/proxy/admin.rs` (`Route::WorkItemUsage`, `serve_admin` takes `&Usage`), `crates/kiln-runtime/src/proxy/server.rs` (dispatch ~:196, `testing::shared`), `crates/kiln-runtime/src/proxy/client.rs` (`work_item_tokens`), `crates/kiln-core/src/sandbox.rs` (`Sandbox::work_item_tokens` default), `crates/kiln-runtime/src/sandbox/docker.rs` (real impl), `crates/kiln-runtime/src/sandbox/runner.rs` (`prepare`), `crates/kiln-runtime/src/config/mod.rs` (`[budget]`), `deploy/kiln.example.toml`
- Test: `usage.rs`, `admin.rs`, `runner.rs`, `config`

**Interfaces:**
- Produces: `Usage::work_item_total(&self, work_item: &str) -> u64`; admin route `GET /work-items/{id}/usage` returning `{"tokens": N}` after the same auth as the others; `ProxyClient::work_item_tokens(&self, id: &str) -> Result<u64, String>`; `Sandbox::work_item_tokens(&self, work_item: &str) -> Result<u64, String>` (default `Ok(0)`, documented as the fake's answer); `BudgetConfig { max_tokens_per_work_item: Option<u64> }`.

- [ ] **Step 1: Write the failing tests.** `usage.rs`: `a_work_items_total_is_never_reset_by_the_hour_or_the_day`, `totals_survive_reopening_and_the_pruning_of_idle_containers`, `an_old_file_without_the_map_still_loads`, `a_container_without_a_work_item_adds_to_no_total`. `admin.rs`: `usage_needs_the_token`, `usage_of_an_unknown_work_item_is_zero`. `runner.rs`: `a_station_over_its_budget_is_refused_before_a_sandbox_exists` (failed with a reason beginning `REFUSED budget`, no sandbox call), `an_unreadable_count_refuses`, `no_cap_means_no_read`, `ideate_has_no_work_item_and_no_cap`. `config`: `budget_parses_and_refuses_unknown_keys`.
- [ ] **Step 2: Run to verify fail** — `cargo test -p kiln-runtime proxy:: sandbox::runner config::`.
- [ ] **Step 3: Implement** the counter as a `work_items: BTreeMap<String, u64>` in `File` with `#[serde(default)]` (a separate map, so `Usage::open`'s pruning does not drop it), incremented in `Usage::add` under the same lock and persist; the route and client beside `list()`; in `prepare()` call the new `Sandbox` method when a cap is set. Hand-back on refusal reuses the existing `REFUSED` failure path; the implement loop turns it into a hand-back with the reason `budget`.
- [ ] **Step 4: Run** the commands and `just check` — PASS. **Commit** `feat: cap the tokens a work item may spend`.

---

## After all tasks

- [ ] Run `just check` and fix whatever fails.
- [ ] Update `docs/design.md`, `docs/coordinator.md`, `deploy/kiln.example.toml`, and the PRD's state diagrams as the spec's "Documents to update" says; do each in the task that makes it true where it is small, and once here for the rest.
- [ ] Switch nothing on. Phase 2 enables plan and implement; turn `[plan] require_approval_from` on only for a first watched live pass, `--dry-run` first.
