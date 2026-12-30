# One config file, and pausing projects from the workbench

## Intent

`kiln-runtime` and `kiln-workbench` each read their own file, which drift apart (the owner's workbench file still named a
removed folder and listed projects by hand). Which Linear projects are paused is set by editing `kiln.toml`. The owner
wants one file, and wants projects, with their pause state, held in the database and paused from the workbench.

## Goals

1. `kiln-workbench --config kiln.toml` works: both commands read the same file.
2. A project is paused or resumed from the workbench, and the runtime obeys from its next pass.
3. No project that is paused today starts work because of the upgrade.

## Non-goals

Adding, removing or renaming projects from the workbench; editing any other setting; pausing a whole product or
repository; stopping work already running; user accounts or a login.

## Anti-goals

- A web page from elsewhere being able to resume a project.
- A database that cannot be read being treated as "nothing is paused".

## Part 1: one config file

- The workbench reads `db_path` (top level, shared) and a `[workbench]` table: `port`, `static_dir`, and optionally
  `hidden_token_file` and `stale_after_secs` (default 1800). It ignores the runtime's other tables, so it starts even
  when the runtime would refuse the file for a loop's setting.
- An unknown key inside `[workbench]` is refused, as unknown keys are today. A `bind` key stays refused.
- The old flat file is not read. A file without `[workbench]` is refused with a message saying to move the keys there.
- The ignored `repo` and `[[projects]]` workbench keys and their notice are removed.
- `deploy/kiln-workbench.example.toml` is folded into `deploy/kiln.example.toml`; the launchd example and
  `docs/coordinator.md` (with its upgrade steps) follow.
- The runtime needs no change for this part beyond tolerating `[workbench]`.

## Part 2: pause state in the database

Projects are already in the database: each recording pass rewrites `catalog_projects` (id, name, product, paused). That
table is rebuilt every time, so pauses go in their own table, in the shared schema (`kiln-api/src/store.rs`):

`project_pauses (project_id TEXT PRIMARY KEY, paused INTEGER NOT NULL, changed_at INTEGER NOT NULL)`

- **Seeding.** When the runtime has its project list (found in Linear, or from `[[projects]]`), it inserts a row for each
  project that has none, taking `paused` from `paused_projects` or the entry's `paused`. It never overwrites a row. So
  today's pauses carry over, and afterwards the file only gives the starting value of a project Kiln has not seen.
  `docs/coordinator.md` and the example say so.
- **A name that matches nothing (my call).** Today a `paused_projects` name with no project in its team refuses the load,
  so that a typo cannot leave a project running. That refusal stays while any project of the team has no row yet, which
  covers the first seeding. Once all have rows it is a warning, so that renaming a paused project in Linear does not stop
  every pass.
- **Obeying.** Everywhere the runtime builds `ProjectConfig.paused`, the stored value wins. What "paused" stops does not
  change. A store that cannot be read refuses the pass.
- **Dry runs** write no rows; they read stored rows if the database exists, else use the file.
- **Showing.** The workbench, and the catalog the runtime records, take `paused` from this table.
- **Losing the database** loses toggles: the next pass seeds from the file again. The guide says so.

## Part 3: the toggle

- **Where (my call):** a new "Projects" page in the main navigation, listing each product's projects with their state and
  a Pause or Resume button. Resume asks for confirmation, because it can start work that spends API credit. The page says
  the change applies from the next pass.
- **Request:** `POST /api/project/<id>/pause`, body `{"paused": true|false}`, `Content-Type: application/json`.
- **Guard:** today's `Host` check stays. For a `POST`, `Origin` must be present and match, and the content type must be
  JSON. `POST` anywhere else stays 405. An id not in the catalog is 404. These checks stop web pages, not programs:
  any process or user on this machine that can reach `127.0.0.1` can send them.
- **Writing:** the workbench opens a read-write connection only for this request, with a busy timeout. It never creates
  the database. If the database or the table is not there yet, it answers with a message to run a pass first.
- The workbench is no longer read-only; its crate description and the guide say what it can write: this table alone.

## Approaches

| Way | Trade-off | |
|---|---|---|
| Workbench writes the database | Small; works with the daemon stopped; the workbench gains write access | **chosen** by the owner |
| Workbench asks the daemon | Workbench stays read-only; needs a new authenticated endpoint and a running daemon | |
| A `kiln-runtime` pause command | No web write at all; no button | not chosen: the owner wants the toggle |

For the config: one file with a `[workbench]` table (chosen), against two files sharing an include, which keeps the drift.

## Order of work

The uncommitted change in which parent issues no longer count as in flight touches `shadow/`, as this does. It lands
first, as its own commit, and this is built on it.

## Testing

Test-first, as the repository asks. At least: the workbench reads a full `kiln.toml`; seeding never overwrites; a stored
pause beats the file in each loop's project list; a stored resume does too; an unreadable store refuses the pass; a
`POST` without a matching `Origin` or with another content type changes nothing.

## Left to the builder

Names of functions and modules, the page's layout within the existing design system, and message wording.
