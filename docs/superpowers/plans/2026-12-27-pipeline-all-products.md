# All-Products Pipeline Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Pipeline screen shows every product's issues on one board, filtered by product; Overview shows limits per product.

**Architecture:** The daemon's recording pass writes a catalog (repositories, products, projects, caps) into the store and records each issue only in the repository that takes it. The GUI server reads its repositories and projects from that catalog instead of `kiln-gui.toml`.

**Tech Stack:** Rust workspace, rusqlite, Leptos (`kiln-gui`), `kiln-ui` components.

**Spec:** `docs/superpowers/specs/2026-12-27-pipeline-all-products-design.md`

## Global Constraints

- Test-driven: write the failing test first (`CLAUDE.md`).
- The GUI server never writes the store and never talks to Linear.
- A product is the `[[products]]` name; without one, the project's `team`.
- Readers take the newest row per identifier across repositories; history is merged across a product's repositories.
- A screen is stale when the oldest `recorded_at` of the repositories shown is too old, or one has none.
- A product's limits are its primary repository's `caps.inFlight` and `caps.awaitingApproval`.
- Each task ends with `just test` and `just lint` passing, then a commit.

## Review Focus

- A product name with non-ASCII or punctuation (`Énergie & Co`): its filter link opens the filtered board (Task 6).
- A store the daemon has not catalogued yet (old daemon, new GUI): empty screens that say so, no error (Task 5).
- An issue that moved between projects, or has rows in two repositories: one card, counted once (Task 4).
- A repository dropped from `kiln.toml`: its issues and products disappear, and it does not make screens stale (Task 3).
- A repository whose pass has never succeeded: the screen reads stale, not fresh (Task 5).

---

### Task 1: Catalog tables in the store

**Files:**
- Modify: `crates/kiln-runtime/src/store/mod.rs` (schema in `Store::open`, two methods, tests)
- Modify: the spec's "Catalog" section: two tables, `catalog_repos` and `catalog_projects`, in place of one, so that a repository with no project still has its caps and time.

**Interfaces:**
- Produces:
  - `catalog_repos(repo TEXT PRIMARY KEY COLLATE NOCASE, is_primary INTEGER NOT NULL, cap_in_flight INTEGER NOT NULL, cap_awaiting_approval INTEGER NOT NULL, recorded_at INTEGER)`
  - `catalog_projects(repo TEXT NOT NULL COLLATE NOCASE, project_id TEXT NOT NULL, product TEXT NOT NULL, project TEXT NOT NULL, paused INTEGER NOT NULL, PRIMARY KEY (repo, project_id))`
  - `pub struct CatalogEntry { pub repo: String, pub primary: bool, pub cap_in_flight: u32, pub cap_awaiting_approval: u32, pub projects: Vec<CatalogProjectEntry> }`
  - `pub struct CatalogProjectEntry { pub project_id: String, pub product: String, pub name: String, pub paused: bool }`
  - `Store::replace_catalog(&self, entry: &CatalogEntry, recorded_at: Option<i64>) -> Result<(), StoreError>`; `None` keeps the stored time.
  - `Store::prune_catalog(&self, keep: &[String]) -> Result<(), StoreError>`

- [ ] **Step 1: Failing tests**
  - `replace_catalog_replaces_only_its_repository`: write `o/a` (projects p1, p2) and `o/b` (p3), rewrite `o/a` with p1 only; rows are `o/a:p1`, `o/b:p3`.
  - `a_catalog_without_a_time_keeps_the_last_one`: write with `Some(100)`, then `None` → 100; a first write with `None` → NULL.
  - `prune_catalog_drops_other_repositories_in_any_case`: `prune_catalog(&["O/A".into()])` keeps `o/a`, drops `o/b` from both tables.
- [ ] **Step 2:** `cargo test -p kiln-runtime catalog` → fails to compile.
- [ ] **Step 3:** Implement; each method in one immediate transaction.
- [ ] **Step 4:** Tests pass. Commit `feat: a catalog of repositories, products and projects in the store`.

### Task 2: The recording pass routes issues and writes the catalog

**Files:**
- Modify: `crates/kiln-runtime/src/linear/plan_routing.rs`, `crates/kiln-runtime/src/shadow/mod.rs`

**Interfaces:**
- Consumes: Task 1.
- Produces: `pub fn records(cfg: &Config, raw: &RawIssue) -> bool` in `plan_routing`: true for a product of fewer than two repositories; otherwise the plan's repository equals `cfg.repo`, and a plan naming no listed repository counts as the primary's.

- [ ] **Step 1: Failing tests**
  - `the_recording_takes_an_issue_in_one_repository_only` (plan_routing): repos `o/App`, `o/site`; a `Repo: o/site` plan → true only with `cfg.repo = o/site`; no plan → only `o/App`; `Repo: x/y` → only `o/App`.
  - `shadow_once_records_only_this_repository_s_issues` (shadow): two-repo product, one issue planned for the other repository → no decision row for it.
  - `shadow_once_writes_the_catalog`: product `Shop` with team `Cityloom` → project rows with product `Shop`, `recorded_at = NOW`, caps 5 and 3, primary true.
  - `without_a_product_the_team_is_the_product`.
  - `a_pass_with_read_errors_keeps_the_last_time`: clean pass at NOW, failing pass at NOW+10 → NOW.
- [ ] **Step 2:** `cargo test -p kiln-runtime shadow` and `plan_routing` → fail.
- [ ] **Step 3:** Implement. Skip before `read_issue`. Call `replace_catalog` after the decisions, with `Some(now)` only when `errors` is empty.
- [ ] **Step 4:** Pass. Commit `feat: record each issue in its own repository, and the catalog`.

### Task 3: The daemon prunes unpaired repositories

**Files:** Modify `crates/kiln-runtime/src/daemon/cmd.rs` (`record_decisions`)

**Interfaces:** Consumes `Store::prune_catalog`, `git::repos::paired`.

- [ ] **Step 1: Failing test** `recording_keeps_only_the_paired_repositories`: extract `fn prune_to_pairs(config: &Path, root: &Path) -> Result<(), String>`; a store holding `o/gone` and a paired repo, a `kiln.toml` with a `[workspace]` listing only the latter → only it remains. Without a `[workspace]` nothing is pruned by this function; `record_decisions` prunes to the one `cfg.repo` after its pass.
- [ ] **Step 2:** Fails. **Step 3:** Implement. **Step 4:** Passes. Commit `feat: drop unpaired repositories from the catalog`.

### Task 4: The reader reads the catalog and several repositories

**Files:**
- Create: `crates/kiln-gui-server/src/catalog.rs`
- Modify: `reader.rs`, `runs.rs`, `testdb.rs` (add both tables to `full`), `lib.rs`; callers in `views/` pass `std::slice::from_ref(&app.config.repo)` for now

**Interfaces:**
- Produces:
  - `pub struct Catalog { pub repos: Vec<CatalogRepo>, pub projects: Vec<CatalogProject> }`, fields as Task 1's columns (`primary`, `name`).
  - `Reader::catalog(&self) -> Result<Catalog, ReadError>` (missing tables: empty).
  - `Catalog::products(&self) -> Vec<String>` (distinct, sorted, case ignored)
  - `Catalog::repos(&self) -> Vec<String>`, `Catalog::repos_of(&self, product: &str) -> Vec<String>`
  - `Catalog::project(&self, project_id: &str) -> Option<&CatalogProject>`
  - `Catalog::caps(&self, product: &str) -> (u32, u32)`: from the product's primary repository.
  - `Catalog::recorded_at(&self, repos: &[String]) -> Option<i64>`: the oldest; `None` when `repos` is empty or one has none.
  - `latest_decisions`, `decision_history`, `attempts`, `recent_attempts`, `running_stations`, `deploy_actions`, `runs_of`, `latest_run_per_item`, `latest_run_of_phase`, `run` take `repos: &[String]` in place of `repo: &str`. `DecisionRow` and `RunRow` gain `pub repo: String`. `feed` and `agent_run` stay per repository.

- [ ] **Step 1: Failing tests**
  - `the_newest_row_per_identifier_wins_across_repositories_and_projects`: CLM-1 in (`o/a`, p1, at 100) and (`o/b`, p2, at 200) → one row, repo `o/b`, at 200.
  - `history_attempts_and_deploys_merge_repositories_in_time_order`.
  - `a_repository_not_asked_for_is_not_read`.
  - `catalog_products_caps_and_oldest_time`: two products; `Shop` has primary `o/a` (caps 4, 2) and `o/b` (9, 9) → `(4, 2)`; times 100 and 50 → `Some(50)`; one NULL → `None`.
  - `a_store_without_the_catalog_reads_as_empty`.
- [ ] **Step 2:** `cargo test -p kiln-gui-server` fails. **Step 3:** Implement: bind the repositories as a JSON array, `repo IN (SELECT value FROM json_each(?1))`; newest per identifier with `ROW_NUMBER() OVER (PARTITION BY identifier ORDER BY at DESC, rowid DESC)`. **Step 4:** Pass. Commit `feat: the GUI reader reads the catalog and several repositories`.

### Task 5: Every screen uses the catalog

**Files:**
- Modify: `crates/kiln-gui-server/src/router.rs`, `views/*.rs`
- Modify: `crates/kiln-gui-bin/src/config.rs`, `lib.rs`
- Modify: `crates/kiln-gui/src/overview/vm.rs` (two strings)

**Interfaces:**
- Consumes: Task 4.
- Produces: `GuiConfig` without `repo` and `projects`; `ProjectEntry` removed. `Config.repo: Option<String>`. `pub fn ignored_keys(config: &Config) -> Option<String>` in `kiln-gui-bin`, printed to stderr by `build_app`.

- [ ] **Step 1: Failing tests**
  - Test support: `db()` seeds catalog repo `o/r` with product `Cityloom` and projects p1 `cityloom`, p2 `my site` (paused), p3 `third`; `put()` raises `recorded_at` to the row's `at`, so existing freshness tests keep their meaning.
  - `screens_show_issues_of_every_catalogued_repository` (overview and attention, two repos).
  - `an_uncatalogued_store_is_empty_and_stale`: decisions but no catalog → 200, no projects, `fresh.stale`.
  - `a_repository_never_recorded_cleanly_makes_the_screen_stale`.
  - `an_issue_shows_the_history_of_all_its_product_s_repositories`; `a_run_and_its_activity_of_a_second_repository_open`.
  - `old_keys_still_load_and_are_named`: `ignored_keys` mentions `repo` and `projects`; a file with neither parses and gives `None`.
- [ ] **Step 2:** Fail. **Step 3:** Implement. Issue page repos = `repos_of(product of the latest row's project)`; `run` searches `catalog.repos()`; `activity` tries each repository and takes the first `Some`; `running` passes all repos. Texts: "… in a project Kiln does not run." and "No products are recorded yet." **Step 4:** Pass. Commit `feat: the GUI takes repositories and projects from the store`.

### Task 6: Pipeline across products, with the filter

**Files:**
- Modify: `crates/kiln-api/src/pipeline.rs`, `lib.rs`
- Modify: `crates/kiln-gui-server/src/router.rs`, `views/pipeline.rs`
- Modify: `crates/kiln-gui/src/pipeline/{mod,vm,view,sample}.rs`, `shared/{router,shell}.rs`, theme CSS for the filter row

**Interfaces:**
- Produces: `Pipeline { fresh, product: Option<String>, products: Vec<String>, columns }`; `IssueCard` gains `product: String`, `project: String`. `GET /api/pipeline` and `GET /api/pipeline/{product}`. `Route::Pipeline("")` is all products. `ChoosePage`, `ChooseVm`, `ProjectLink`, `ChooseView` are removed. `PipelineVm` gains `filters: Vec<FilterLink { label: String, href: String, current: bool }>`; `CardVm` gains `source: String` ("product · project").

- [ ] **Step 1: Failing server tests** `the_board_holds_every_product_s_issues`; `the_filter_keeps_one_product_s_cards_runs_and_staleness` (a stale repository of the other product does not mark it stale; the phase's last run is from the shown repositories); `unknown_product_is_404`; `a_product_name_with_accents_and_an_ampersand_is_found` (`/api/pipeline/%C3%89nergie%20%26%20Co`).
- [ ] **Step 2: Failing front-end tests** `the_filter_lists_all_products_and_marks_the_current_one` (labels "All products", then each; `aria-current="page"` on one; hrefs `#/pipeline`, `#/pipeline/<encoded>`); `a_card_says_its_product_and_project`; `the_api_path` (`""` → `/api/pipeline`); hostile product names stay text.
- [ ] **Step 3:** Run, see them fail, implement. The product segment is percent-decoded and length-limited but not character-limited (split the decoding out of `route_key`): it is only compared in memory. The filter is a `nav` with `aria-label="Product"`. `NotFound` text becomes "No product is called that." with a link to all products.
- [ ] **Step 4:** Pass. Commit `feat: Pipeline shows all products and filters by product`.

### Task 7: Overview limits per product

**Files:** Modify `kiln-api/src/overview.rs`, `kiln-gui-server/src/{router.rs,views/mod.rs,views/overview.rs}`, `kiln-gui/src/{shared/limits.rs,overview/vm.rs,overview/view.rs,overview/sample.rs}`

**Interfaces:**
- Produces: `Limits { products: Vec<ProductLimits { product: String, in_flight: Counted, prs_awaiting: Counted }>, merging, heavy_builds }`; `ProjectSummary` gains `product: String`. `PR_LIMIT` is removed (`IN_FLIGHT_LIMIT` stays for `heavy_builds`).

- [ ] **Step 1: Failing tests** `each_product_is_counted_against_its_primary_s_caps` (two products with different caps); front end: the limits row names each product with "used/limit" twice; a project card's "Loops in flight" uses its product's limit and its name links to `#/pipeline/<product>`.
- [ ] **Step 2:** Fail. **Step 3:** Implement. **Step 4:** Pass. Commit `feat: Overview limits per product`.

### Task 8: Issue and run links, docs, and a look in the browser

**Files:** Modify `kiln-api/src/{issue,run}.rs`, their server views, `kiln-gui/src/{issue,run}/vm.rs`, `deploy/kiln-gui.example.toml`, `docs/coordinator.md`

**Interfaces:** `Issue` gains `product: String`, `Run` gains `product: Option<String>`; both pages' project links go to `Route::Pipeline(product)`.

- [ ] **Step 1: Failing tests** `the_project_link_opens_its_product_s_board` in both view-models.
- [ ] **Step 2:** Fail, implement, pass.
- [ ] **Step 3:** Remove `repo` and `[[projects]]` from the example config; describe the catalog and the Pipeline filter in `docs/coordinator.md`.
- [ ] **Step 4:** `just check` passes.
- [ ] **Step 5:** Run `kiln-gui` against a sample store with two products in the scratchpad; in the browser check all products, each filter, a card's issue page and Overview limits.
- [ ] **Step 6:** Commit `docs: the all-products Pipeline`.
