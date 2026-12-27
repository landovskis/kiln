# kiln-workbench Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One package, `kiln-workbench`, replaces `kiln-gui`, `kiln-gui-server` and `kiln-gui-bin`, and `kiln-runtime` no longer depends on it.

**Architecture:** The store's schema moves to `kiln_api::store` so the store and the server share it. The three crates then become modules `ui`, `server` and `command` of one package, with the server's dependencies left out of wasm32. Operator-facing names follow.

**Tech Stack:** Rust 2024 workspace, rusqlite, tiny_http, Leptos 0.8, Trunk, just.

**Spec:** [docs/superpowers/specs/2026-12-27-kiln-workbench-design.md](../specs/2026-12-27-kiln-workbench-design.md)

## Global Constraints

- Same pages, API and configuration keys as today. No fallback to the old names.
- No SQLite or server code in the wasm bundle. `kiln-api` gains no dependency. No dependency version changes.
- Every test that passes today is kept or replaced. Baseline: 3269 passed, 0 failed, 25 ignored.
- Names: command `kiln-workbench`; `kiln-workbench.toml`; `deploy/kiln-workbench.example.toml`; `deploy/kiln.workbench.plist.example` with label `app.cityloom.kiln.workbench`; `scripts/build-workbench.sh`; `just build-workbench`; `WorkbenchConfig`; prose "the Kiln workbench".
- Earlier files under `docs/superpowers/` are not rewritten.
- Use `git mv`, so history follows the files.

## Review Focus

- A database made by an older version, opened by the new store: it gains the columns and keeps its rows (existing migration tests in `store/mod.rs`; they must pass unchanged).
- An upgrade with the old service still loaded: the new one cannot bind the port. The guide says to stop the old one first (Task 3 test).
- Trunk building the wrong target: a blank page with a successful build (Task 2, browser check).
- A `static_dir` still pointing at `crates/kiln-gui/dist`: every page is missing. The guide names the new folder (Task 3 test).
- The workbench started before the store has any table: an empty, stale page, not an error (existing reader tests).

---

### Task 1: The store's schema in `kiln-api`

**Files:**
- Create: `crates/kiln-api/src/store.rs`; modify `crates/kiln-api/src/lib.rs` (`pub mod store;`, not glob re-exported)
- Modify: `crates/kiln-runtime/Cargo.toml`, `crates/kiln-runtime/src/store/{mod,catalog,feed,runs,daemon}.rs`
- Modify: `crates/kiln-gui-server/src/{reader,testdb}.rs`

**Interfaces — Produces** (`kiln_api::store`):
- `pub const CATALOG, DECISIONS, PIPELINE, FEEDS, RUNS, DAEMON: &str` — each a batch of `CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS`, at the latest schema.
  - `CATALOG`: `catalog_repos`, `catalog_projects`
  - `DECISIONS`: `decisions` with all ten columns (`title`, `state`, `pr_number`, `pr_head` last, in that order) and its index
  - `PIPELINE`: `deploy_actions`, `station_attempts` and its index, `station_runs`, `intake_passes`, `plan_passes`, `merge_stops` (table only), `merge_passes`, `steps`
  - `FEEDS`, `RUNS`, `DAEMON`: everything `feed::create_tables`, `runs::create_tables`, `daemon::create_tables` create today
- `pub const ALL: [&str; 6]`
- `pub const ATTEMPT_OUTCOME: &str`, `pub const NEWEST_ACTIONS: &str`, moved verbatim from `reader.rs`

Tables only the runtime reads (`ideate_passes`, `implement_passes`, `ports`, `implement_rounds`, `implement_marks`, `merge_batches`) and every migration, including the `merge_stops` unique index, stay in the runtime.

- [ ] **Step 1: Write the failing test** in `store/mod.rs`: `the_store_makes_the_tables_kiln_api_declares`. Run `kiln_api::store::ALL` into an in-memory database and open a `Store` in a temp dir. For every table of the first, assert that `SELECT name, type, "notnull", dflt_value, pk FROM pragma_table_info(?1)` gives the same rows in both.
- [ ] **Step 2:** In `kiln-runtime/Cargo.toml`, add `kiln-api = { version = "0.1.0", path = "../kiln-api" }` to `[dependencies]`. Run `cargo test -p kiln-runtime the_store_makes`. Expected: compile error, no `store` in `kiln_api`.
- [ ] **Step 3:** Create `store.rs`, moving the SQL out of the runtime files. The runtime executes the constants where it executed its own text; the migrations stay after them. Run the same command. Expected: PASS.
- [ ] **Step 4: Replace the contract tests** (they need the server):
  - `the_gui_reader_still_understands_the_feeds` → `the_feeds_are_stored_as_the_workbench_reads_them`: same writes; assert the raw rows of `station_runs` (`expires_at` 500), `station_feeds` (`withheld` 0, `capped` 1, `last_action_at` 101) and `station_actions` (`1, 101, "Bash", "ls"`); keep the query-plan assertions on `kiln_api::store::NEWEST_ACTIONS`.
  - `the_gui_reader_still_understands_the_store` → `the_store_writes_the_values_the_workbench_reads`: same writes; select the raw rows and assert the same values as today, with `place` `"InReview"` and `owner` `"merge"`.
  - `the_gui_reads_the_catalog_this_store_writes` → `the_catalog_is_stored_as_the_workbench_reads_it`: same entry; assert the raw rows (`is_primary` 1, caps 4 and 2, `recorded_at` 7, project `p1`, `Shop`, `web`, `paused` 1).
  - `feed.rs` tests import `ATTEMPT_OUTCOME` from `kiln_api::store`.
- [ ] **Step 5:** Delete the `kiln-gui-server` dev-dependency. In the server, `reader.rs` imports the two queries from `kiln_api::store`, and `testdb.rs` drops its own DDL except `DECISIONS_OLD`: `full()` runs `ALL`; `old()` runs `DECISIONS_OLD`, `PIPELINE`, `FEEDS`; `add_catalog` runs `CATALOG`.
- [ ] **Step 6:** Add to `reader.rs` tests `the_reader_reads_the_values_the_store_writes`: on `testdb::full`, insert a decision with place `"InReview"`, owner `"merge"`; assert `latest_decisions` gives `PlaceName::InReview` and `Owner::Merge`.
- [ ] **Step 7:** `just test && just lint`. Expected: no failures. `grep -c gui crates/kiln-runtime/Cargo.toml` prints 0.
- [ ] **Step 8:** Commit `refactor: share the store schema through kiln-api`.

### Task 2: One package

**Files:**

| From | To (under `crates/kiln-workbench/`) |
|---|---|
| `kiln-gui/{index.html,Trunk.toml}` | same names |
| `kiln-gui/src/{activity,issue,health,pipeline,run,overview,shared}` | `src/ui/`, with new `src/ui/mod.rs` |
| `kiln-gui-server/src/*` | `src/server/`, `lib.rs` becoming `mod.rs` |
| `kiln-gui-server/examples/make_fixture.rs` | `examples/make_fixture.rs` |
| `kiln-gui-bin/src/{lib.rs,config.rs}` | `src/command/{mod.rs,config.rs}` |
| `kiln-gui-bin/src/main.rs` | `src/main.rs` |

Also: new `Cargo.toml` and `src/lib.rs`; `scripts/build-gui.sh` → `scripts/build-workbench.sh`; `deploy/kiln-gui.example.toml` → `deploy/kiln-workbench.example.toml`; `justfile`; `.gitignore`; `Cargo.lock`.

**Interfaces — Produces:** modules `kiln_workbench::{ui, server, command}`; `server` and `command` under `#[cfg(not(target_arch = "wasm32"))]`; `lib.rs` keeps `#[wasm_bindgen(start)] pub fn mount()` calling `ui::shared::browser::mount()`; binary `kiln-workbench`; feature `test-support`.

- [ ] **Step 1: Move the files** as in the table. Write `Cargo.toml`: `crate-type = ["cdylib", "rlib"]`; `[[bin]] name = "kiln-workbench"`; the three crates' dependencies merged, with `rusqlite`, `tiny_http` and `toml` under `[target.'cfg(not(target_arch = "wasm32"))'.dependencies]`; dev-dependencies `leptos` (`ssr`) and `kiln-core`; the example's `required-features`.
- [ ] **Step 2: Point the path-reading tests at the new places** (these are the failing tests):
  - `command/mod.rs`: example `../../../../deploy/kiln-workbench.example.toml`, ending `crates/kiln-workbench/dist`; script `scripts/build-workbench.sh` containing `crates/kiln-workbench`; guide `../../../../docs/coordinator.md`; built bundle at `CARGO_MANIFEST_DIR/dist`
  - `server/hidden.rs` scans `src/server` only (`command` and `main` print on purpose)
  - `ui/shared/text.rs` and `ui/issue/view.rs` scan `src/ui`
  - `ui/shared/shell.rs`: `include_str!("../../../index.html")`
  - `main.rs` usage and messages say `kiln-workbench`
- [ ] **Step 3:** Fix module paths (`crate::` → `crate::ui::` / `crate::server::`; `kiln_gui_server::` → `crate::server::`). `main.rs` has an empty `main` on wasm32 and its present body, gated, elsewhere. Run `cargo test -p kiln-workbench`. Expected: FAIL only in the tests of Step 2 that read the script, the example and the guide.
- [ ] **Step 4:** Rename and edit the script, the example config (`static_dir = "/path/to/kiln/crates/kiln-workbench/dist"`, comments), the guide's mentions of the folder and script, `.gitignore`, and `make_fixture.rs` (`static_dir` = `CARGO_MANIFEST_DIR/dist`, file `kiln-workbench.fixture.toml`). `index.html` gets `data-target-name="kiln_workbench"` on the `rel="rust"` link. `justfile`: `build-workbench` replaces `build-gui` (also in `check`); `build-wasm` is `cargo build --target wasm32-unknown-unknown -p kiln-workbench --lib`. `testdb.rs` temp prefix `kiln-workbench-reader`.
- [ ] **Step 5:** `just check`. Expected: passes; at least 3271 passed, 25 ignored.
- [ ] **Step 6:** `cargo tree -p kiln-workbench --target wasm32-unknown-unknown -e normal | grep -cE "rusqlite|tiny_http"`. Expected: `0`.
- [ ] **Step 7:** In the scratchpad, `cargo run -p kiln-workbench --example make_fixture --features test-support -- <scratch>/fixture.db`, serve it with `kiln-workbench --config <scratch>/kiln-workbench.fixture.toml`, and open it. Expected: the Overview renders with fixture data and no console errors. Stop the server.
- [ ] **Step 8:** Commit `refactor!: merge the GUI crates into kiln-workbench`.

### Task 3: Names and docs

**Files:** `deploy/kiln.gui.plist.example` → `deploy/kiln.workbench.plist.example`; `docs/coordinator.md`; `docs/design.md`; `CLAUDE.md`; comments in `crates/`.

**Interfaces — Consumes:** `kiln_workbench::command`. **Produces:** `server::router::WorkbenchConfig` (was `GuiConfig`).

- [ ] **Step 1: Write the failing test** in `command/mod.rs`, `the_guide_says_how_to_leave_the_old_names`: the guide contains `launchctl bootout`, `app.cityloom.kiln.gui`, `kiln-workbench.toml`, `crates/kiln-workbench/dist` and `deploy/kiln.workbench.plist.example`; and `include_str!` of that plist contains `<string>app.cityloom.kiln.workbench</string>`.
- [ ] **Step 2:** `cargo test -p kiln-workbench the_guide_says`. Expected: compile error, the plist is missing.
- [ ] **Step 3:** Move and rewrite the plist (paths `/path/to/kiln-workbench`, `.toml`, `.log`). Update the guide, with an "Upgrading from kiln-gui" section in this order: `launchctl bootout gui/$(id -u)/app.cityloom.kiln.gui`, rename the config, set `static_dir`, rebuild, `launchctl bootstrap` the new plist. Update the crate table in `design.md` and the layout and commands in `CLAUDE.md`. Rename `GuiConfig`, and "the GUI" in comments, test names and user-visible messages.
- [ ] **Step 4:** `just check && just policy-test`. Expected: passes. If Docker is not running, say so.
- [ ] **Step 5:** `git grep -nIiE "kiln[-_.]gui|GuiConfig|build-gui|\bGUI\b" -- . ':!docs/superpowers'`. Expected: only the upgrade section and the test that pins it.
- [ ] **Step 6:** Commit `refactor!: rename the GUI's command, config and service to kiln-workbench`.
