# One `kiln-workbench` package

## Intent

`kiln-gui`, `kiln-gui-server` and `kiln-gui-bin` become one package, `kiln-workbench`, and everything an operator
names (command, config, launchd service, docs) takes that name.

## Goals, non-goals, anti-goals

- Goal: one package in `crates/kiln-workbench`; the same pages, API and configuration keys as today.
- Non-goals: new features; merging `kiln-api`; rewriting earlier plans and specs under `docs/superpowers/`.
- Anti-goals: SQLite or the server in the wasm bundle; losing tests in the move.

## Approaches

1. One package, command keeps the name `kiln-gui`: installed setups keep working, but two names remain.
2. **One package, everything renamed (picked):** one name; installed setups need updating by hand.
3. Merge only server and command: no target split needed, but not the full merge.

## Design

- `src/ui/` (front end), `src/server/` (API), `src/command/` (configuration and handler), `src/lib.rs`, `src/main.rs`.
- Server dependencies are declared for `cfg(not(target_arch = "wasm32"))`, and `server` and `command` are compiled
  only there. On wasm32, `main` is empty.
- `index.html` names the library target for Trunk. The `test-support` feature and the `make_fixture` example stay.
- `kiln-runtime` does not depend on `kiln-workbench`; see below.

| Today | Becomes |
|---|---|
| command `kiln-gui` | `kiln-workbench` |
| `kiln-gui.toml`, `deploy/kiln-gui.example.toml` | `kiln-workbench.toml`, `deploy/kiln-workbench.example.toml` |
| `deploy/kiln.gui.plist.example`, label `app.cityloom.kiln.gui` | `deploy/kiln.workbench.plist.example`, `app.cityloom.kiln.workbench` |
| `scripts/build-gui.sh`, `just build-gui` | `scripts/build-workbench.sh`, `just build-workbench` |
| `GuiConfig`, "the Kiln GUI" in comments and docs | `WorkbenchConfig`, "the Kiln workbench" |

## The store contract

Today `kiln-runtime`'s tests open the server's reader on a database the real store wrote, which needs a dependency on
the server. `kiln-runtime` is to depend on `kiln-api` instead. It is a binary with no library target.

1. **Schema in `kiln-api` (proposed):** `kiln_api::store` holds, as plain strings, the table definitions the server
   reads and the two queries whose index use is tested. The store creates its tables from them, and so does the
   server's `testdb`. `kiln-api` gains no dependency. Tables cannot drift apart. What is lost: no test writes with the
   real store and reads with the real reader, so a disagreement about what a column holds could go unnoticed. Tests on
   each side of the written and read values narrow that gap without closing it.
2. Move those tests to `kiln-workbench`: keeps the round trip, but `kiln-runtime` needs a new library target and the
   workbench's tests then depend on it.

The index tests stay in `kiln-runtime`, against the real store and the shared queries.

No fallback to the old names. `docs/coordinator.md` gets the upgrade steps: stop the old service, rename the config,
point `static_dir` at `crates/kiln-workbench/dist`, rebuild, load the new plist.

## Checks

`just check`; every test that passes today is kept, or replaced as above; `just policy-test` is unaffected. The built
page is opened from `kiln-workbench` on a fixture database.

## Left to the builder

Order of the moves, and how tests that read file paths are rewritten (failing first).
