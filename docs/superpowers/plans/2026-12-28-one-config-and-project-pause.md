# One Config File and Project Pause Toggle Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `kiln-runtime` and `kiln-workbench` read one `kiln.toml`, and Linear projects are paused and resumed from the workbench, with the state in the database.

**Architecture:** A `project_pauses` table holds the pause state. The shadow pass seeds it from the file, every loop overlays it on its project list, and the workbench reads it and writes it through one guarded `POST`. The workbench reads its own settings from a `[workbench]` table of `kiln.toml`.

**Tech Stack:** Rust 2024, rusqlite (bundled SQLite), tiny_http, toml, Leptos 0.8 (CSR), web-sys. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-28-one-config-and-project-pause-design.md`

## Global Constraints

- Test-driven: write the failing test first and watch it fail.
- Table, exactly: `project_pauses (project_id TEXT PRIMARY KEY, paused INTEGER NOT NULL, changed_at INTEGER NOT NULL)`.
- `[workbench]` keys: `port`, `static_dir`, optional `hidden_token_file`, `stale_after_secs` (default 1800). `db_path` stays top level. A `bind` key is refused. The server listens on 127.0.0.1 only.
- Request, exactly: `POST /api/project/<id>/pause`, body `{"paused": true|false}`, `Content-Type: application/json`. No token.
- The workbench writes this table alone and never creates the database.
- A database that cannot be read is never treated as "nothing is paused".
- Each task ends with `just format`, then `just lint` and `just test` passing, then one commit ending `Co-Authored-By: Claude Sonnet 5.6 <noreply@anthropic.com>`.

## Review Focus

- A database from before this change (no `project_pauses`): the workbench shows the line, not "store unreadable" (Task 3).
- A new project appears in a team whose `paused_projects` holds a renamed project's old name: the load is refused and the message says to fix `kiln.toml` (Task 2).
- A project recorded by two repositories of one product: listed once, and one toggle covers both (Task 3, Task 4).
- Pausing while a shadow pass is running: the toggle is not overwritten by the pass (Task 2).
- The database is locked when the button is pressed: a "busy, try again" message, and nothing shown as changed (Task 4, Task 5).

## File Structure

| File | Responsibility |
|---|---|
| `crates/kiln-api/src/store.rs` | the table, in `CATALOG` |
| `crates/kiln-runtime/src/store/pauses.rs` (new) | seed and read pauses |
| `crates/kiln-runtime/src/linear/team_projects.rs` | overlay on the project list |
| `crates/kiln-workbench/src/command/config.rs` | read `[workbench]` of `kiln.toml` |
| `crates/kiln-workbench/src/server/writer.rs` (new) | the one write |
| `crates/kiln-workbench/src/server/views/projects.rs` (new) | `GET /api/projects` |
| `crates/kiln-api/src/projects.rs` (new) | wire types |
| `crates/kiln-workbench/src/ui/projects/{mod,vm,view}.rs` (new) | the page |

---

### Task 0: Commit the parent-issue cap fix

The worktree holds an uncommitted, already tested change (16 files under `crates/`: parent issues no longer count as in flight). The spec requires it to land first.

- [ ] **Step 1:** Run `git status --short`; expect those 16 modified files plus `docs/superpowers/`.
- [ ] **Step 2:** Run `just format-check && just lint && just test`; expect exit 0.
- [ ] **Step 3:** `git add crates && git commit` with subject `fix: a parent of sub-issues does not count as in flight`.
- [ ] **Step 4:** `git add docs/superpowers && git commit` with subject `docs: design and plan for one config file and project pause`.

---

### Task 1: One config file

**Files:**
- Modify: `crates/kiln-workbench/src/command/config.rs`, `command/mod.rs`, `src/main.rs`, `examples/make_fixture.rs`
- Modify: `deploy/kiln.example.toml`, `deploy/kiln.workbench.plist.example`, `docs/coordinator.md`, `crates/kiln-runtime/src/config/mod.rs` (test only)
- Delete: `deploy/kiln-workbench.example.toml`

**Interfaces:**
- Produces: `Config { db_path: PathBuf, port: u16, static_dir: PathBuf, hidden_token_file: Option<PathBuf>, stale_after_secs: i64 }`; `Config::parse(text: &str) -> Result<Config, String>` takes the whole `kiln.toml`.

- [ ] **Step 1: Write the failing tests** in `command/config.rs`, replacing the flat-file tests:

```rust
const MINIMAL: &str = "db_path = \"/d\"\n[workbench]\nport = 8788\nstatic_dir = \"/s\"\n";

#[test]
fn reads_its_table_and_ignores_the_runtime() {
    let c = Config::parse(&format!("{MINIMAL}\n[daemon]\nanything = 1\n[[products]]\nname = \"A\"\n")).unwrap();
    assert_eq!((c.db_path, c.port, c.stale_after_secs), (PathBuf::from("/d"), 8788, 1800));
}

#[test]
fn an_unknown_key_of_the_table_is_refused() {
    for key in ["bind = \"0.0.0.0\"", "repo = \"o/r\"", "nope = 1"] {
        let err = Config::parse(&format!("{MINIMAL}{key}\n")).unwrap_err();
        assert!(err.contains(key.split(' ').next().unwrap()), "{err}");
    }
}

#[test]
fn the_old_flat_file_says_where_the_keys_go() {
    let err = Config::parse("db_path = \"/d\"\nport = 8788\nstatic_dir = \"/s\"\n").unwrap_err();
    assert!(err.contains("[workbench]"), "{err}");
}
```

Keep the existing port-0 and missing-key tests in the new shape. In `command/mod.rs`, point the example test at `deploy/kiln.example.toml`. In the runtime's `config/mod.rs`, add `a_workbench_table_is_accepted`: the file a passing load test there uses, with `[workbench]\nport = 1\nstatic_dir = "/s"` appended, loads with no problems (it should pass at once; it pins the behaviour).

- [ ] **Step 2:** `cargo test -p kiln-workbench command` fails to compile or asserts.
- [ ] **Step 3: Implement.** Parse into a private `struct File { db_path: PathBuf, workbench: Option<Section> }` (unknown top-level keys ignored) with `Section` `deny_unknown_fields`. Missing table message: `kiln.toml has no [workbench] table: put port and static_dir there`. Remove `repo`, `projects`, `Project` and `ignored_keys`. `USAGE` becomes `usage: kiln-workbench --config <kiln.toml>`. `make_fixture` writes the new shape.
- [ ] **Step 4:** Move the example's keys and comments into a `[workbench]` table of `deploy/kiln.example.toml`, delete the old example, and point the plist and every `kiln-workbench.toml` mention in `docs/coordinator.md` at `kiln.toml`. Add an upgrade section: move `port`, `static_dir`, `hidden_token_file`, `stale_after_secs` into `[workbench]`, delete `kiln-workbench.toml`.
- [ ] **Step 5:** `just lint && just test` passes. Commit `feat: the workbench reads its settings from kiln.toml`.

---

### Task 2: The runtime stores and obeys pauses

**Files:**
- Modify: `crates/kiln-api/src/store.rs`, `crates/kiln-runtime/src/store/mod.rs` (declare module), `shadow/mod.rs`, `linear/team_projects.rs`, `deploy/kiln.example.toml`, `docs/coordinator.md`
- Create: `crates/kiln-runtime/src/store/pauses.rs`

**Interfaces:**
- Produces: the `project_pauses` table in `kiln_api::store::CATALOG`;
  `Store::seed_pauses(&self, projects: &[ProjectConfig], now: i64) -> Result<(), StoreError>`;
  `pub fn read_pauses(db_path: &Path) -> Result<HashMap<String, bool>, StoreError>` (read-only; empty when the file or table is absent);
  `team_projects::resolve(cfg: Config, lister: &dyn ProjectLister, stored: &HashMap<String, bool>) -> Result<Config, String>`.

- [ ] **Step 1: Failing tests in `store/pauses.rs`:**
  - `seeding_never_overwrites`: seed `p1` paused, seed `p1` unpaused; `read_pauses` gives `p1 => true`.
  - `no_database_and_no_table_read_as_empty`: a missing path (still missing afterwards) and an empty SQLite file both give an empty map.
  - `a_file_that_is_not_a_database_is_an_error`: write `b"not a database"`; `read_pauses(..).is_err()`.
- [ ] **Step 2:** `cargo test -p kiln-runtime pauses` fails.
- [ ] **Step 3: Implement** with `INSERT OR IGNORE`, `OpenFlags::SQLITE_OPEN_READ_ONLY` and `BUSY_TIMEOUT`; test table existence through `sqlite_master`.
- [ ] **Step 4: Failing tests in `linear/team_projects.rs`** (use `with_product`, `found`, and pass an empty map in the existing tests):
  - `a_stored_pause_beats_the_file`: file pauses `Docs` (p2), stored `{p1: true, p2: false}` → p1 paused, p2 not.
  - `a_stored_pause_applies_to_a_hand_written_project`: via `load_with`, a `[[projects]]` entry with `paused = false` and a database row `true` → paused.
  - `an_unmatched_name_is_refused_while_a_project_has_no_row`: paused `["Dcos"]`, found p1 and p2, stored only p1 → `Err` containing `Dcos` and `kiln.toml`.
  - `an_unmatched_name_is_only_a_warning_once_all_have_rows`: same with rows for p1 and p2 → `Ok`.
  - `an_unreadable_database_refuses_the_load`: `db_path` holds junk → `load_with` is `Err`.
- [ ] **Step 5: Implement.** `load_with` calls `read_pauses(&cfg.db_path)` before anything else that uses the projects, passes it to `resolve`, then sets `paused` on every `cfg.projects` entry with a row, on both the products and no-products paths. The warning goes to stderr with the same wording as the refusal.
- [ ] **Step 6: Failing tests in `shadow/mod.rs`:** `a_shadow_pass_seeds_pauses` (after `shadow_once`, `read_pauses` holds each configured project with its value); `a_shadow_pass_keeps_a_toggle` (row `p1 => true` set first, `cfg` says unpaused; still `true` afterwards).
- [ ] **Step 7:** Call `store.seed_pauses(&cfg.projects, now)?` in `shadow_once` before `replace_catalog`. This is the only seeding site: the workbench can only toggle catalogued projects, which a shadow pass wrote, and dry runs never run one.
- [ ] **Step 8:** In the example and guide say that `paused_projects` (and `paused`) give only the starting value of a project Kiln has not seen; the database then decides; deleting the database loses toggles.
- [ ] **Step 9:** `just lint && just test`. Commit `feat: project pauses are kept in the database`.

---

### Task 3: The workbench shows stored pauses, and lists projects

**Files:**
- Modify: `crates/kiln-workbench/src/server/catalog.rs`, `server/router.rs`, `server/views/mod.rs`, `crates/kiln-api/src/lib.rs`
- Create: `crates/kiln-api/src/projects.rs`, `crates/kiln-workbench/src/server/views/projects.rs`

**Interfaces:**
- Consumes: the table from Task 2.
- Produces: `kiln_api::{Projects { projects: Vec<ProjectRow> }, ProjectRow { id: String, name: String, product: String, paused: bool }, PauseState { paused: bool }}` (`PauseState` has `deny_unknown_fields`); `GET /api/projects`, ordered by product, name, id.

- [ ] **Step 1: Failing tests.** In `catalog.rs`: `a_stored_pause_beats_the_recorded_one` (catalog says `false`, row says `true` → `true`, and the reverse); `catalog_reads_a_database_without_the_pause_table` (`DROP TABLE project_pauses`, catalog still reads, recorded values). In `views/projects.rs`: `lists_each_project_once` (`support::db`, plus `p1` recorded for a second repository → ids `p1, p2, p3` once each, `p2.paused`). In `kiln-api`, add the three types to the `round_trips` tests.
- [ ] **Step 2:** `cargo test -p kiln-api && cargo test -p kiln-workbench server` fails.
- [ ] **Step 3: Implement.** When `sqlite_master` has the table, select `COALESCE(p.paused, c.paused)` with `LEFT JOIN project_pauses p ON p.project_id = c.project_id`; else the old query. Route `["", "api", "projects"]`; dedupe by id as `views/overview.rs` does.
- [ ] **Step 4:** `just lint && just test`. Commit `feat: the workbench reads stored pauses and lists projects`.

---

### Task 4: The pause request

**Files:**
- Create: `crates/kiln-workbench/src/server/writer.rs`
- Modify: `server/{mod,http,serve,router,reader}.rs`, `src/lib.rs` docs, `command/mod.rs`, `docs/coordinator.md`

**Interfaces:**
- Consumes: `PauseState`.
- Produces: `Req` gains `content_type: Option<String>` and `body: Vec<u8>`; `Reader::path(&self) -> &Path`;
  `pub enum WriteError { NotRecorded, UnknownProject, Busy, Broken(String) }`;
  `pub fn set_pause(db: &Path, project_id: &str, paused: bool, now: i64) -> Result<(), WriteError>`.

- [ ] **Step 1: Failing tests in `writer.rs`:** `sets_and_replaces_a_pause`; `an_unknown_project_writes_nothing`; `a_missing_database_is_not_created` (`NotRecorded`, path absent); `a_database_without_the_table_is_not_recorded`; `a_locked_database_is_busy` (hold `BEGIN EXCLUSIVE` on a second connection).
- [ ] **Step 2: Implement** with `SQLITE_OPEN_READ_WRITE` (no `CREATE`), a 2000 ms busy timeout, and one immediate transaction: check the table, check `catalog_projects` holds the id, then `INSERT ... ON CONFLICT(project_id) DO UPDATE SET paused = ?2, changed_at = ?3`.
- [ ] **Step 3: Failing guard tests in `http.rs`.** For `POST /api/project/p1/pause` with a good `Host`: good `Origin` and `application/json` (also `application/json; charset=utf-8`) → `Ok`; no `Origin` → 403; foreign `Origin` → 403; `text/plain` or none → 415; `POST /api/overview` and `POST /` → 405.
- [ ] **Step 4: Implement** that rule in `Guard::check`; bad `Host` stays 403 first.
- [ ] **Step 5: Failing router tests:** `post_pauses_a_project` (200, body `{"paused":true}`, the row is written, `GET /api/projects` shows it); unknown id → 404; `not json` and `{"paused":1,"x":2}` → 400 with no row; no database → 409 whose error contains `shadow once`; locked → 503 `store busy`; `GET /api/project/p1/pause` → 404. In `serve.rs`, a real-socket test: the body arrives; a body over 1024 bytes → 413 and no row; a `POST` without `Origin` → 403 and no row.
- [ ] **Step 6: Implement.** `serve.rs` reads the body only for `POST`, through `take(1025)`. Route `["", "api", "project", id, "pause"]` for `POST`, with `route_key(id)` and `now()`.
- [ ] **Step 7:** Replace "read-only" claims (module docs in `reader.rs` stay true of the reader; the crate's and guide's "Security" wording say the workbench writes `project_pauses` only, and that any program on the machine can send the request).
- [ ] **Step 8:** `just lint && just test`. Commit `feat: pause and resume a project over the API`.

---

### Task 5: The Projects page

**Files:**
- Create: `crates/kiln-workbench/src/ui/projects/{mod,vm,view}.rs`
- Modify: `ui/mod.rs`, `ui/shared/{router,nav,app,api,browser,testing}.rs`, `docs/coordinator.md`

**Interfaces:**
- Consumes: `GET /api/projects`, the `POST` of Task 4, `PauseState`.
- Produces: `Route::Projects` (`#/projects`); `Api::post_json(&self, path: &str, body: &str) -> impl Future<Output = Result<String, ApiFailure>>`;
  `use_feed_with_refresh<T>(path) -> (RwSignal<Feed<T>>, impl Fn() + Clone)`, with `use_feed` built on it;
  in `vm.rs`: `page(feed: &Feed<Projects>) -> ProjectsPage { notice: Option<String>, groups: Option<Vec<Group>> }`, `Group { product: String, rows: Vec<Row> }`, `Row { name: String, status: &'static str, action: &'static str, path: String, body: String, confirm: Option<String> }`, `failure_text(f: &ApiFailure) -> &'static str`.

- [ ] **Step 1: Failing tests.** Router: `Route::parse("#/projects") == Route::Projects` and `href` round-trips. Nav: labels `["Overview", "Pipeline", "Projects", "Health"]`. `vm.rs`: a running row has status `Running`, action `Pause`, `body == r#"{"paused":true}"#`, `confirm == None`; a paused row has `Paused`, `Resume`, and `confirm == Some("Resume web? Kiln may start work on it, which spends API credit.")` for a project named `web`; `path == "/api/project/p1/pause"` with the id percent-encoded by `router::encode`; groups follow product order; `failure_text` for `Busy` is `The store is busy. Nothing changed; try again.`, for `Status(409)` `Nothing is recorded yet. Run kiln-runtime shadow once.`, otherwise `The change could not be saved.`
- [ ] **Step 2: Implement** router, nav (update its doc comment) and `vm.rs`.
- [ ] **Step 3:** Add `post_json` to `Api`, `FakeApi` (records path and body) and `BrowserApi` (the existing `fetch_text`, generalised to take a method and body, setting `Content-Type: application/json`; the browser sends `Origin` itself).
- [ ] **Step 4: Failing view test** in the style of the health view's: the rendered page holds the heading `Projects`, the note `A change applies from the next pass.`, each name, status and button; with no projects, `No projects are recorded yet.`
- [ ] **Step 5: Implement** `view.rs` with the `kiln_ui` components the health page uses. A click asks `window.confirm_with_message` when `confirm` is set, posts, then calls refresh; a failure shows `failure_text` and leaves the row as the server last reported it. Buttons are disabled while a request is out. Each button's accessible name includes the project's name.
- [ ] **Step 6:** `just check` passes. Describe the page in the guide's "The workbench".
- [ ] **Step 7: Verify in the browser** on a copy of the database: copy `~/.local/share/kiln/kiln.db` to the scratchpad, run the workbench on a spare port with a scratch `kiln.toml`, pause and resume a project, and check the row with `sqlite3`. Do not toggle against the live database: a resume starts real work if the daemon runs.
- [ ] **Step 8:** Commit `feat: a Projects page to pause and resume`.

---

## After merging (the owner's machine)

Add `[workbench]` to `~/.config/kiln/kiln.live.toml` with `port` and `static_dir`, then run `shadow once` before using the page. This is not part of any task: it edits files outside the repository.
