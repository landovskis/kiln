# A worker per product Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Run each loop for each product on its own worker, so a slow product no longer delays the others.

**Architecture:** A *unit* (a product, or the single root repository when `kiln.toml` has no `[[products]]`) becomes part of every wake-up, every loop's backoff and slot, and every pass lock. The daemon starts one worker per (loop, unit) and queues sweeps per unit. Each loop receives its unit and runs over that product's repositories only.

**Tech Stack:** Rust workspace (`kiln-core`, `kiln-api`, `kiln-runtime`, `kiln-workbench`), SQLite via `rusqlite`, `just`.

**Spec:** `docs/superpowers/specs/2026-12-29-worker-per-product-design.md`

## Global Constraints

- Every schema change is additive: `CREATE TABLE IF NOT EXISTS`, and `ALTER TABLE ... ADD COLUMN` guarded by `pragma_table_info`, as `restarts` is.
- No new `kiln.toml` keys. The loop switches, `[runner]` and `[sandbox]` stay one for all products.
- A unit's key (queue, state table, logs) is its raw name. Only the lock file name uses `lock_slug`: lowercase, every character outside ASCII letters and digits becomes `-`. Two units whose slugs match are refused at start-up.
- Logs and rows never carry a wake-up's contents or a secret.
- Test-first (repository rule). Run `just format` before each commit; `just check` must pass at the end of the last task.
- Commit messages end with the attribution lines the session gives (`Co-Authored-By` and `Claude-Session`).
- Tasks 2 to 4 pass the placeholder unit `crate::daemon::units::TRANSITIONAL` (`""`) where the real unit is not yet known. Task 5 deletes the constant, so any leftover fails to compile.
- Do the work in a git worktree (superpowers:using-git-worktrees).

## Review Focus

- A Linear delivery for a project no unit has is dropped; one with no project wakes every unit. (Tasks 2, 5)
- Two product names that slug alike are refused, not silently sharing a lock. (Task 1)
- A panic or timeout in one unit's loop backs off that unit's loop only. (Task 4)
- Wake-ups queued before the upgrade (no product) are closed once, and an old database opens. (Task 3)
- A unit whose repositories cannot be prepared is refused alone; the other units still run. (Task 6)

---

### Task 1: Units from the configuration

**Files:**
- Create: `crates/kiln-runtime/src/daemon/units.rs`
- Modify: `crates/kiln-runtime/src/daemon/mod.rs` (`pub mod units;`), `crates/kiln-runtime/src/config/mod.rs`

**Interfaces:**
- Produces:
  - `Config::unit(&self) -> &str`: the name of the product that lists `self.repo`, else `self.repo`.
  - `pub struct Unit { pub name: String, pub repos: Vec<String>, pub projects: Vec<String> }` (`Debug, Clone, PartialEq, Eq`). `projects` are Linear project ids.
  - `pub fn units(loaded: &[(PathBuf, Config)]) -> Result<Vec<Unit>, String>`: one unit per `[[products]]` entry (its repos in listed order; the ids of `cfg.projects` whose `team` equals the product's team); with no products, one unit named by the first config's `repo` holding all its project ids. `Err` names two units whose slugs match.
  - `pub fn lock_slug(name: &str) -> String`.
  - `pub(crate) const TRANSITIONAL: &str = ""`.

- [ ] **Step 1: Write the failing tests** in `daemon/units.rs`:
  `a_product_is_a_unit_with_its_repos_and_its_teams_projects`, `without_products_the_root_repository_is_the_one_unit`, `two_names_that_slug_alike_are_refused` (`"City Loom"` and `"city-loom"`), `lock_slug_lowercases_and_replaces_other_characters_with_a_dash` (`"Cityloom App"` is `"cityloom-app"`, `"O/Name"` is `"o-name"`). Build configs as `config::tests` does: `testutil::config(vec![])`, then set `cfg.products`, `cfg.projects`, `cfg.repo`.
- [ ] **Step 2:** Run `cargo test -p kiln-runtime daemon::units`. Expected: FAIL (module missing).
- [ ] **Step 3:** Implement the items above.
- [ ] **Step 4:** Same command. Expected: PASS.
- [ ] **Step 5:** `git add -A crates && git commit -m "feat: units, the products a worker serves"`

### Task 2: A wake-up names its product

**Files:**
- Modify: `crates/kiln-core/src/wake.rs`, `crates/kiln-core/src/hooks_map.rs`; every construction of `Wake` in `kiln-runtime` (`daemon/scheduler.rs`, `receiver.rs`, `worker.rs`, `cmd.rs`, `equivalence_tests.rs`, `store/daemon.rs`)

**Interfaces:**
- Produces:
  - `Wake { kind: LoopKind, project: Option<String>, issue: Option<String>, product: String, reason: Reason }`. `same_key` and `covers` also require equal `product`. `normalised()` keeps it.
  - `next_due(queue: &[Pending], kind: LoopKind, product: &str, now: i64) -> Option<usize>`.
  - `pub struct ProjectUnit { pub project: String, pub product: String }`.
  - `Expect<'a> { repo, product: &'a str, products: &'a [String], tracker_org, linear_projects: &'a [ProjectUnit], default_branch }`.
  - `map_github` wakes carry `e.product`. `map_linear`: a delivery with a project in `linear_projects` yields the three wakes (intake, plan, implement) for that project's product; a project not listed yields none; no project yields the three for each name in `e.products`.

- [ ] **Step 1: Write the failing tests** in `wake.rs`: `rows_of_different_products_never_merge`, `a_whole_loop_wake_covers_only_its_own_products_rows`, `next_due_takes_only_the_asked_products_rows`, `global_kinds_drop_project_and_issue_but_keep_the_product`. In `hooks_map.rs`: `a_github_delivery_wakes_the_product_of_its_repository`, `a_linear_delivery_for_a_project_goes_to_its_products_wakes`, `a_linear_delivery_for_an_unknown_project_is_dropped`, `a_linear_delivery_without_a_project_wakes_every_product`. Adapt the existing tests to the new `Expect`.
- [ ] **Step 2:** `cargo test -p kiln-core wake hooks_map`. Expected: FAIL.
- [ ] **Step 3:** Implement the interfaces. In `kiln-runtime`, give every `Wake` construction `product: TRANSITIONAL.to_string()`, the receiver `products: &[TRANSITIONAL.to_string()]` and a `ProjectUnit` per configured project with product `TRANSITIONAL`, and `next_due` callers `TRANSITIONAL`. Behaviour stays that of one unit.
- [ ] **Step 4:** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat: a wake-up names its product`.

### Task 3: The store keeps the product

**Files:**
- Modify: `crates/kiln-api/src/store.rs` (`DAEMON`), `crates/kiln-runtime/src/store/daemon.rs`, `crates/kiln-runtime/src/store/loops.rs`; callers in `daemon/`

**Interfaces:**
- Consumes: `Wake.product` (Task 2).
- Produces:
  - `wakeups.product TEXT` (in the `CREATE TABLE`, and added to an old table in `create_tables`). `enqueue` selects and writes by (kind, product); `take_due(&self, kind: LoopKind, product: &str, now: i64) -> Result<Option<(i64, Wake)>, StoreError>` returns the wake with its product.
  - `Store::close_wakes_without_product(&self, now: i64) -> Result<u32, StoreError>`: sets `done_at = now` on unfinished rows whose product is NULL; returns the count.
  - Table `daemon_unit_loops (kind TEXT NOT NULL, product TEXT NOT NULL, <the columns of daemon_loops>, PRIMARY KEY (kind, product))`. `loop_state`, `record_sweep`, `last_sweep`, `record_run_start`, `record_run_end`, `bump_timeouts` each gain a `product: &str` parameter after `kind` and use it. `daemon_loops` stays created and unread.

- [ ] **Step 1: Write the failing tests** in the stores' test modules: `queued_wakes_of_two_products_are_kept_apart`, `take_due_takes_only_the_asked_products_row`, `backoff_and_sweep_are_kept_per_kind_and_product`, `rows_without_a_product_are_closed_and_rows_with_one_are_not` (a second call returns 0), `an_old_wakeups_table_gains_the_product_column` (create the table without it, open the store, insert and read a row).
- [ ] **Step 2:** `cargo test -p kiln-runtime store::`. Expected: FAIL.
- [ ] **Step 3:** Implement. Callers in `daemon/` pass `TRANSITIONAL`.
- [ ] **Step 4:** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat: the store keeps each wake-up's and loop's product`.

### Task 4: One worker per product and loop

**Files:**
- Modify: `crates/kiln-runtime/src/daemon/worker.rs`, `scheduler.rs`, `watchdog.rs`, `cmd.rs`, `equivalence_tests.rs`

**Interfaces:**
- Consumes: Task 1 `units`, Task 3 store API.
- Produces:
  - `Running { kind: LoopKind, product: String, started: i64, started_mono: u64 }` (`Debug, Clone, PartialEq, Eq`); `Slots = Arc<Mutex<Vec<Running>>>`; `new_slots() -> Slots`; `slot(kind)` is removed.
  - `run_one(store, runner, kind, product: &str, now, cfg, slots, inflight, clock, mono_ms)`: backoff, `take_due` and the slot all by (kind, product).
  - `spawn_workers(db_path, kinds: &[LoopKind], units: &[String], runner, cfg, notify, stop, slots, inflight, now, mono)`: one thread per distinct (kind, unit).
  - `scheduler::sweep(store, loops: &[LoopKind], units: &[String], now, w, reason)` queues one whole-loop wake per loop and unit and records each sweep; `spawn_scheduler(db_path, loops, units: Vec<String>, cfg, clock, notify, stop)`; `tick` checks `sweep_due` per (loop, unit).
  - `watchdog::overdue(running: &[Running], mono_ms: u64, d: &Deadlines) -> Option<(LoopKind, String)>`; it records `bump_timeouts(kind, &product, now)` and logs `loop <kind> (<product>) exceeded its deadline; exiting`.
  - `AssembleOpts.units: Vec<String>`. `assemble` calls `store.close_wakes_without_product(started)` first (before `requeue_taken_at_start`), logging the count. `run_daemon` fills `units` from `units(&loaded)?`.

- [ ] **Step 1: Write the failing tests** (fake `Runner`, as the existing worker tests): `a_slow_run_of_one_product_does_not_hold_up_another_products_run_of_the_same_loop` (the runner for `"a"` blocks on a channel; `"b"`'s implement wake finishes meanwhile; then release `"a"`), `a_panic_backs_off_only_its_own_product`, `a_timeout_is_recorded_against_the_overdue_product_alone`, `the_scheduler_queues_one_whole_loop_wake_per_loop_and_product`, `last_sweep_is_kept_per_product`, `a_clean_stop_waits_for_every_products_run`. Adapt the existing tests to one unit; they must otherwise pass unchanged.
- [ ] **Step 2:** `cargo test -p kiln-runtime daemon::`. Expected: FAIL.
- [ ] **Step 3:** Implement. Callers that passed `TRANSITIONAL` to the store, scheduler, workers and watchdog now pass the real unit names.
- [ ] **Step 4:** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat: a worker per product and loop`.

### Task 5: The receiver routes to products

**Files:**
- Modify: `crates/kiln-runtime/src/daemon/receiver.rs`, `daemon/cmd.rs`, `daemon/units.rs`

**Interfaces:**
- Consumes: `Unit` (Task 1), `Expect` and `ProjectUnit` (Task 2).
- Produces: `Accept { units: Vec<Unit>, window: Window, kinds: Vec<LoopKind> }` (replacing `repos` and `linear_projects`); `HooksSetup { cfg: HooksConfig, units: Vec<Unit> }`. A GitHub delivery is matched against each unit's `repos` (exact comparison, as now) and mapped with that unit's name as `product`. A Linear delivery is mapped with every unit's projects as `ProjectUnit` and every unit's name as `products`. `TRANSITIONAL` is deleted.

- [ ] **Step 1: Write the failing tests** with the receiver `Harness`: `a_github_delivery_queues_wakes_for_the_product_that_lists_its_repository`, `a_linear_delivery_with_a_project_queues_wakes_for_that_products_loops_only`, `a_linear_delivery_without_a_project_queues_wakes_for_every_product`, `a_linear_delivery_for_a_project_no_product_has_is_dropped`. Adapt `Harness::with_repos` to build units.
- [ ] **Step 2:** `cargo test -p kiln-runtime daemon::receiver`. Expected: FAIL.
- [ ] **Step 3:** Implement; delete `TRANSITIONAL` and fix every compile error by using the real unit.
- [ ] **Step 4:** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat: the receiver routes deliveries to their product`.

### Task 6: A loop runs for one product

**Files:**
- Modify: `crates/kiln-runtime/src/loops/mod.rs` (`LoopArgs`), `git/repos.rs`, `loops/work.rs`, `loops/ideate.rs`, `daemon/cmd.rs` (`RealRunner`, `IdeateInterval`, `RecordingRunner`), and the `LoopArgs { .. }` construction sites

**Interfaces:**
- Produces:
  - `LoopArgs { config: PathBuf, root: PathBuf, unit: Option<String> }`; `LoopArgs::new(config, root) -> LoopArgs` (unit `None`); `LoopArgs::for_unit(&self, unit: &str) -> LoopArgs`. Replace every struct-literal construction with `new`.
  - `roots_and_skips`: when `args.unit` is `Some(u)` and `[workspace]` pairs repositories, only the repositories of the product named `u` are prepared, and an unknown `u` is an `Err`. Without a workspace the unit changes nothing.
  - `RealRunner::run` builds `self.args.for_unit(&wake.product)` for every loop. `ideate_each_product` drops the cross-product skip (`if stopped { return None }`); the pass row still records `stopped_on`. `IdeateInterval` reads the last ended pass of the wake's product from `ideate_passes` and uses that product's `interval_hours`.

- [ ] **Step 1: Write the failing tests:** `roots_keep_only_the_repositories_of_the_named_product` and `without_a_workspace_the_unit_filter_changes_nothing` (`git::repos` tests, `Recorder` shell), `a_unit_whose_repositories_cannot_be_prepared_is_refused_alone` (`loops/work.rs`: `LoopOutcome::Refused` for that unit; another unit's pass unaffected), `an_ideate_pass_runs_for_the_wakes_product_only`, `a_sweep_wake_runs_when_that_products_interval_has_passed_whatever_another_product_did` (`IdeateInterval`).
- [ ] **Step 2:** `cargo test -p kiln-runtime loops:: git::repos daemon::cmd`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat: each loop runs for the product that woke it`.

### Task 7: Pass locks per product

**Files:**
- Modify: `crates/kiln-runtime/src/shared/lock.rs`, `daemon/start.rs`, `daemon/cmd.rs` (the held-lock warning in `assemble`), `main.rs` (`lock_path`, `plan_lock_path`), `loops/mod.rs` (`merge_lock_path`), `loops/ideate.rs` (`ideate_lock_path`), and every pass that takes one of these locks

**Interfaces:**
- Produces: `loop_lock_path(kind: LoopKind, db_path: &Path, unit: &str) -> PathBuf` returning `<db dir>/<kind name>-<lock_slug(unit)>.lock`; the six per-kind functions are removed and each pass takes `loop_lock_path(kind, &cfg.db_path, cfg.unit())`. `warn_held_locks(db_path: &Path, loops: &[LoopKind], units: &[String]) -> Result<Vec<(LoopKind, String)>, String>`. `daemon.lock` and `notify.lock` are unchanged.

- [ ] **Step 1: Write the failing tests:** `lock_paths_differ_by_kind_and_by_unit`, `the_same_kind_and_unit_always_give_the_same_path`, `a_pass_of_one_unit_finds_its_lock_busy_while_another_unit_runs` (`try_lock` on two paths). Update the tests that assert `plan.lock` and the other old names.
- [ ] **Step 2:** `cargo test -p kiln-runtime lock`. Expected: FAIL.
- [ ] **Step 3:** Implement. Find every take site with `rg "_lock_path|pass_lock|begin_live_pass"`.
- [ ] **Step 4:** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat: a pass lock per loop and product`.

### Task 8: Sandbox preparation never overlaps

**Files:**
- Modify: `crates/kiln-runtime/src/daemon/cmd.rs` (`InfraFirst`)

**Interfaces:**
- Produces: `InfraFirst` holds a `Mutex<()>` taken around each call of `prepare`.

- [ ] **Step 1: Write the failing test** `two_concurrent_runs_never_overlap_their_preparation`: a `Prepare` that increments an `AtomicUsize`, sleeps 50 ms, asserts the count is 1, then decrements; run two threads through `InfraFirst::run`.
- [ ] **Step 2:** `cargo test -p kiln-runtime daemon::cmd::tests::two_concurrent`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Same command. Expected: PASS.
- [ ] **Step 5:** Commit `fix: sandbox preparation runs one at a time`.

### Task 9: Logs, workbench and documentation

**Files:**
- Modify: `daemon/worker.rs`, `daemon/cmd.rs` (log lines that name a loop), `crates/kiln-workbench/src/server/daemon.rs`, `server/views/health.rs`, `testdb.rs`, `docs/guide/daemon.md`, `docs/guide/products.md`, `docs/design.md`

**Interfaces:**
- Consumes: `daemon_unit_loops` and `wakeups.product` (Task 3).
- Produces: log lines read `the <kind> loop (<product>) ...`. `WakeRow` gains `product: Option<String>`. The health view reads `daemon_unit_loops` and shows one row per (loop, product), with the product beside the loop's name.

- [ ] **Step 1: Write the failing tests:** workbench tests (`testdb.rs` fixtures): `pending_wakeups_carry_their_product`, `health_lists_a_row_per_loop_and_product`; and a worker test `the_lock_busy_and_store_error_lines_name_the_product`.
- [ ] **Step 2:** `cargo test -p kiln-workbench -p kiln-runtime`. Expected: FAIL.
- [ ] **Step 3:** Implement. Docs: `daemon.md` says workers are per product and a hung run still restarts the whole daemon (only that product's loop is then backed off); `products.md` says what runs per product; `design.md` where it describes `daemon_loops`.
- [ ] **Step 4:** `just check`. Expected: PASS (format, lint, tests, front-end builds, docs).
- [ ] **Step 5:** Commit `feat: say the product in logs and the workbench; document it`.
