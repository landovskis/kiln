# Overview Three Cards Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Overview shows three cards: Recently Completed, Needs Attention, Running.

**Architecture:** `/api/overview` gains a `completed` list derived from the stored decisions. The GUI view-model and view are cut down to the three cards.

**Tech Stack:** Rust, rusqlite, serde, Leptos, `kiln_ui` (`ul.cards` / `li.card`).

**Spec:** `docs/superpowers/specs/2026-12-27-overview-three-cards-design.md`

## Global Constraints
- Window: 7 days (`7 * 86_400` s), inclusive; newest first, ties by key.
- Card order and titles: "Recently Completed", "Needs Attention", "Running".
- Empty texts: "Nothing completed in the last 7 days.", "Nothing needs your attention."
- New strings go in `shared/strings.rs` with English and French.
- `projects`, `limits`, `no_action` stay in the API. No change to `kiln-runtime`.
- Test first. No commits unless the user asks.

## Review Focus
- A reopened issue closed again shows its second completion time (Task 1).
- An issue moved between projects appears once, under its newest project (Task 1).
- Later passes over a Done issue do not move its time (Task 1).
- A store made before decisions had titles still lists completed issues, titled by key (Task 1, 2).
- Hostile or very long titles in the completed list stay text and wrap (Task 2).

---

### Task 1: Completion times in the API and server

**Files:**
- Modify: `crates/kiln-api/src/overview.rs`, `crates/kiln-api/src/lib.rs` (tests)
- Modify: `crates/kiln-gui-server/src/reader.rs`, `crates/kiln-gui-server/src/views/overview.rs`
- Modify: `crates/kiln-gui/src/overview/sample.rs` (new field, `completed: vec![]`)

**Interfaces (produces):**
- `kiln_api::CompletedRow { pub key: String, pub project: String, pub title: Option<String>, pub at: i64 }`, deriving as `WaitingRow` does.
- `Overview.completed: Vec<CompletedRow>` with `#[serde(default)]`.
- `Reader::completed_at(&self, repo: &str) -> Result<BTreeMap<String, i64>, ReadError>`: identifiers whose newest decision is `Closed`, each with the first `Closed` time after its last other decision.

- [ ] **Step 1: Failing tests**

In `reader.rs`:
```rust
#[test]
fn completed_at_is_the_first_closed_time_of_the_latest_closed_run() {
    let dir = TempDir::new();
    let db = testdb::full(&dir.db());
    for (issue, place, at) in [
        ("CLM-1", "Plan", 10), ("CLM-1", "Closed", 20), ("CLM-1", "Closed", 30),
        ("CLM-2", "Closed", 10), ("CLM-2", "Plan", 20), ("CLM-2", "Closed", 40), ("CLM-2", "Closed", 50),
        ("CLM-3", "Closed", 10), ("CLM-3", "Plan", 20),
    ] {
        testdb::decision(&db, "o/r", issue, place, "—", at);
    }
    testdb::decision(&db, "o/other", "CLM-9", "Closed", "—", 10);
    let got = Reader::open(&dir.db()).completed_at("o/r").unwrap();
    assert_eq!(got.into_iter().collect::<Vec<_>>(), [("CLM-1".to_string(), 20), ("CLM-2".to_string(), 40)]);
}
```
Also assert `completed_at("o/r") == Ok(Default::default())` on a missing database.

In `views/overview.rs`:
```rust
#[test]
fn completed_lists_the_last_seven_days_newest_first() {
    const AT: i64 = 1_000_000;
    let edge = AT - 7 * 86_400;
    let dir = TempDir::new();
    let db = db(&dir);
    put(&db, "p1", "CLM-1", "Closed", "—", edge - 1, Some("too old"));
    put(&db, "p1", "CLM-2", "Closed", "—", edge, None);
    put(&db, "p1", "CLM-3", "Closed", "—", AT - 10, Some("moved"));
    put(&db, "p2", "CLM-3", "Closed", "—", AT - 5, Some("moved"));
    put(&db, "gone", "CLM-4", "Closed", "—", AT - 1, Some("unlisted"));
    put(&db, "p1", "CLM-5", "Plan", "intake", AT - 1, Some("open"));
    let app = App::new(Reader::open(&dir.db()), config(), 4321, Box::new(|| AT));
    let got: Vec<_> = body(&app).completed.into_iter().map(|c| (c.key, c.project, c.title, c.at)).collect();
    assert_eq!(got, [
        ("CLM-3".into(), "my site".into(), Some("moved".into()), AT - 10),
        ("CLM-2".into(), "cityloom".into(), None, edge),
    ]);
}
```
In `kiln-api/src/lib.rs`: put one `CompletedRow` in `every_type_round_trips_through_json`, and add `an_overview_without_completed_still_parses_as_empty` modelled on the `unlisted_issues` test.

- [ ] **Step 2:** `cargo test -p kiln-api -p kiln-gui-server` fails to compile (no `completed`).
- [ ] **Step 3: Implement.** One grouped query over `decisions`, not a correlated subquery per row (the table grows every pass):
```sql
WITH l AS (SELECT identifier, COALESCE(MAX(CASE WHEN place <> 'Closed' THEN at END), -1) AS open_at
           FROM decisions WHERE repo = ?1 GROUP BY identifier)
SELECT d.identifier, MIN(d.at) FROM decisions d JOIN l ON l.identifier = d.identifier
WHERE d.repo = ?1 AND d.at > l.open_at GROUP BY d.identifier
```
In the view, take each identifier's newest row from the existing `latest_decisions` result for project and title; skip unconfigured projects.
- [ ] **Step 4:** `cargo test -p kiln-api -p kiln-gui-server` passes.

---

### Task 2: Three cards

**Files:**
- Modify: `crates/kiln-gui/src/overview/{mod.rs,vm.rs,view.rs,sample.rs}`, `shared/strings.rs`, `shared/mod.rs`
- Delete: `crates/kiln-gui/src/shared/limits.rs` (only the Overview uses it)

**Interfaces:**
- Consumes: `Overview.completed`, `CompletedRow`.
- Produces: `OverviewVm { freshness, unlisted, no_projects, completed: Vec<CompletedItem>, waiting: Vec<WaitingItem>, check: Vec<RowVm> }`; `CompletedItem { key, title, href, project, when: String }`. `ProjectCard`, `NowRow`, `GroupVm` go.
- Strings: `RECENTLY_COMPLETED` ("Recently Completed" / "Terminés récemment"), `NEEDS_ATTENTION` ("Needs Attention" / "À traiter"), `NOTHING_COMPLETED` (… / "Rien n’a été terminé au cours des 7 derniers jours."), `NOTHING_NEEDS_ATTENTION` (… / "Rien ne demande votre attention."), `COMPLETED_AT` ("completed {time}" / "terminé le {time}"). `RUNNING_NOW` English becomes "Running".

- [ ] **Step 1: Failing tests.** Add to the sample `completed`: `CLM-890` ("Done thing", cityloom, `1_709_214_000`) and `TOOLS-2` (no title, tools, `1_709_210_000`).

`vm.rs`:
```rust
#[test]
fn completed_rows_show_title_or_key_project_and_time() {
    let vm = OverviewVm::from_api(&sample::overview());
    let got: Vec<_> = vm.completed.iter().map(|c| (c.key.as_str(), c.title.as_str(), c.href.as_str(), c.project.as_str(), c.when.as_str())).collect();
    assert_eq!(got, [
        ("CLM-890", "Done thing", "#/issue/CLM-890", "cityloom", "completed 2024-02-29 13:40 UTC"),
        ("TOOLS-2", "TOOLS-2", "#/issue/TOOLS-2", "tools", "completed 2024-02-29 12:33 UTC"),
    ]);
}
```
`view.rs`:
```rust
#[test]
fn the_page_is_three_cards_in_order_and_nothing_else() {
    // render with_rows() with <p>"the running list"</p> as children
    assert_eq!(tags(&h, "li").iter().filter(|t| attr(t, "class") == Some("card")).count(), 3);
    let order = [">Recently Completed</h2>", ">Needs Attention</h2>", "the running list"];
    // each found, positions strictly increasing
    assert_eq!(h.matches("<h2").count(), 2);
    for gone in ["Projects", "Limits", "In flight", "No action", "Waiting for you", "Loops in flight"] {
        assert!(!said(&h).contains(gone), "{gone}");
    }
}

#[test]
fn needs_attention_holds_waiting_then_check_rows() {
    let text = said(&render(&with_rows()));
    assert!(text.find("Handed back: needs a decision").unwrap() < text.find("detail of Unknown place").unwrap());
}

#[test]
fn empty_cards_say_so() {
    // completed, waiting and check all empty
    assert!(text.contains("Nothing completed in the last 7 days.") && text.contains("Nothing needs your attention."));
}
```
Extend `overview_view_renders_text_not_markup` and `a_long_unbroken_title_or_tag_wraps` with a completed row titled `HOSTILE` and one of 5 000 `W`.

Existing tests: delete those for project cards, limits, "No action" and group counts; rewrite the hrefs, status-tag chips (`["Approve", "Approve", "Decide"]`) and section-order tests to the new page; keep the notice, freshness, unlisted, no-projects, link-safety and approve-on-GitHub tests.

- [ ] **Step 2:** `cargo test -p kiln-gui` fails.
- [ ] **Step 3: Implement.** `<ul class="cards">` with three `li.card`; the third holds `{children()}`, which stays outside any reactive closure so a new overview reading does not redraw Running. Before the first reading the first two cards show "Waiting for the first reading from the line.". `no_projects` moves to the lines under the heading. Update the module docs and remove the `GroupView`, `ProjectCardView`, `NowRowView` components.
- [ ] **Step 4:** `cargo test -p kiln-gui` passes.

---

### Task 3: Docs, checks, look at the page

**Files:** `docs/coordinator.md` (the `kiln-gui` overview description near line 470, and "Running now" near line 523).

- [ ] **Step 1:** Describe the three cards, including the 7-day window and that the time is when Kiln first saw the issue Done.
- [ ] **Step 2:** `just check` passes.
- [ ] **Step 3:** Build a fixture with `cargo run -p kiln-gui-server --example make_fixture --features test-support -- <scratch>/fixture.db`, run `kiln-gui` on its config, and check the Overview in the browser at desktop and mobile widths: three cards, Done issues listed.
