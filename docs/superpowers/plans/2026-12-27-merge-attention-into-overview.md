# Merge Attention into Overview Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans.

**Goal:** One Overview page and one `/api/overview` endpoint hold everything; Attention is gone.

**Architecture:** The server's `views/attention.rs` stops being an endpoint and builds the `check` and `no_action` rows
that `views/overview.rs` returns. The Overview view-model and view draw them with the shared `rows` module.

**Tech Stack:** Rust, Leptos, serde.

**Spec:** `docs/superpowers/specs/2026-12-27-merge-attention-into-overview-design.md`

## Global Constraints

- Order: Waiting for you, Check, Running now, Projects, Limits, No action. Check and No action hidden when empty.
- Titles keep counts: "Check (2)", "No action (1)".
- No commits unless the user asks.

## Review Focus

- Issues of unconfigured projects must not be named in `check` or `no_action`.
- A server link that is not an app route must not become an anchor.
- An old bookmark `#/attention` must open Overview.

Each is pinned by a test below.

### Task 1: API and server

**Files:** `kiln-api/src/{overview,lib}.rs`, delete `kiln-api/src/attention.rs`; `kiln-gui-server/src/{router,hidden}.rs`,
`src/views/{attention,overview,health,mod}.rs`; `kiln-gui-bin/src/lib.rs`.

**Produces:** `Overview { .., check: Vec<AttentionRow>, no_action: Vec<AttentionRow> }` (both `serde(default)`);
`AttentionRow`, `Link` in `overview.rs`.

- [ ] Move the tests of `views/attention.rs` to read `/api/overview` (`check`, `no_action`; `waiting` is the old
  decide). The unlisted and stale cases now assert `check.is_empty()`. Add: `/api/attention` is 404. Retarget the
  `/api/attention` paths in `health.rs`, `hidden.rs`, `kiln-gui-bin`. Run `cargo test -p kiln-gui-server`: fails.
- [ ] Add the fields; replace `attention()` with `check_rows(app, rows) -> Vec<AttentionRow>` and
  `no_action_rows(app, rows) -> Result<Vec<AttentionRow>, ReadError>` over the configured rows; delete the route,
  `decide_rows`, `configured_rows`, `unlisted_issues`, the `Attention` type. Tests pass.

### Task 2: GUI

**Files:** `kiln-gui/src/overview/{vm,view,sample}.rs`, `src/shared/{router,nav,app,shell,rows}.rs`, `src/lib.rs`,
delete `src/attention/`.

**Produces:** `GroupVm { title: String, rows: Vec<RowVm> }`; `OverviewVm { check: Option<GroupVm>, no_action:
Option<GroupVm>, .. }`, `None` when empty.

- [ ] Tests: vm titles and `None` when empty; view order; hostile hrefs and text in `check`/`no_action` (moved from the
  attention view); `#/attention` parses to `Route::Overview`; nav is Overview, Pipeline, Health. Run
  `cargo test -p kiln-gui`: fails.
- [ ] Implement; rows use `row_vm(row, false)`. Delete the Attention screen and `Route::Attention`. Tests pass.

### Task 3: Docs and verification

- [ ] Drop the attention list from `docs/coordinator.md` and `docs/design.md`.
- [ ] `just format`, `just check`: passes.
- [ ] Serve the fixture database and look at Overview in the browser.
