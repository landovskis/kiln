# Pipeline: all products, filtered by product

## Intent

The Pipeline screen shows one project of one repository at a time. It should show every product's issues on one board,
with a filter by product.

A **product** is what `kiln.toml` calls one: a Linear team shipped from one or more repositories (`[[products]]`).
Without a `[workspace]` there are no `[[products]]`; a project's product is then its `team`.

## Goals

- One board with the issues of every product, in the existing columns.
- A filter: all products, or one. The choice is in the URL, so it survives a reload and can be linked.
- New Linear projects and repositories appear without editing `kiln-gui.toml`.
- Every card's issue and run links open.

## Non-goals

- Filtering by project or repository, or picking several products at once.
- Product filters on Overview, Attention or Health.
- Any write path or Linear access in the GUI.

## Approaches

1. **The daemon records the products in the store; the GUI reads them.** Touches daemon, store, API and GUI; nothing is
   configured twice. **Chosen.**
2. List products, repositories and projects in `kiln-gui.toml`. No daemon change, but it repeats `kiln.toml`, project ids
   included, and a new project stays hidden until added.
3. Tag each configured project with a product, one repository only. Smallest, but other repositories stay invisible.

## Design

### Catalog

Two new tables: `catalog_repos (repo, is_primary, cap_in_flight, cap_awaiting_approval, recorded_at)` and `catalog_projects
(repo, project_id, product, project, paused)`, so a repository with no project still has its caps and time.

- The recording pass (`shadow_once`) replaces its repository's rows in one transaction each time it runs.
  `recorded_at` advances only when the pass had no read errors (builder's call, matching how a recording is failed today).
- The daemon's recording deletes rows of repositories no longer paired.
- A repository whose pass fails keeps its last rows.

### One row per issue

Today, in a product of several repositories, each recording pass places every issue of the team, so the store holds one
decision per repository. The pass will record only the issues its repository takes, by the plan routing the loops already
use (`linear/plan_routing.rs`). An issue whose plan names no listed repository is recorded by the product's primary.

- Readers take the newest row per **identifier** (not per project, so an issue moved between projects shows once).
- Intake and plan run only in the primary, so an issue's history (places, attempts, runs, deploy actions, agent
  activity) is merged across all of its product's repositories, not read from one.
- Rows written before this change are not migrated. An issue no pass reads any more keeps its newest old row; its
  history is complete either way.

### GUI server

- Every screen takes its repositories and projects from the catalog, not from `kiln-gui.toml`. This widens Overview,
  Attention and Health to all products too: otherwise they would disagree with Pipeline.
- `GET /api/pipeline` returns all products; `GET /api/pipeline/{product}` one. An unknown product is a 404. The answer
  carries the list of product names and the selected one; each card carries its product and project.
- A phase's "last run" is the newest among the repositories shown.
- A screen is stale when the *oldest* `recorded_at` among the repositories shown is too old, so one that stopped
  recording is not hidden by the others, and a quiet one with nothing to record is not called stale.

### Overview limits

Overview shows issues in flight and PRs awaiting approval, used against limit, for each product instead of one pair
against the built-in 5.

- The catalog records each repository's `caps.inFlight` and `caps.awaitingApproval`.
- A product's limit is its **primary's** caps: intake, which runs once per product in the primary, is what enforces them.
- Without a `[workspace]`, teams that share the one repository are each shown that repository's caps (builder's call).
- The merging note is unchanged.

### Front end

- `#/pipeline` is the board of all products; the "choose a project" list goes away.
- Above the board, a row of links: "All products" and one per product, the current one marked.
- `#/pipeline/{product}` is the filtered board. Links that named a project now name its product.
- Each card shows "product · project".

### Configuration

`repo` and `[[projects]]` in `kiln-gui.toml` become optional and unused; the server says so once at start when they are
present, so existing files still load. `deploy/kiln-gui.example.toml` and `docs/coordinator.md` are updated.

Until the daemon has recorded once after the upgrade, the catalog is empty and the screens say there are no products yet.

## Testing

Test first: store (catalog replace and prune), shadow pass (routing), server views (two products, several repositories,
a duplicate old row, unknown product, stale repository), view-models and markup (filter links, card labels). Then the
built GUI against a sample database in the browser.

## Left to the builder

Names of types and functions, the SQL, and the filter's styling (following `kiln-ui`).
