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
- `kiln-runtime`'s tests depend on `kiln-workbench`. They then also compile the front end's dependencies.

| Today | Becomes |
|---|---|
| command `kiln-gui` | `kiln-workbench` |
| `kiln-gui.toml`, `deploy/kiln-gui.example.toml` | `kiln-workbench.toml`, `deploy/kiln-workbench.example.toml` |
| `deploy/kiln.gui.plist.example`, label `app.cityloom.kiln.gui` | `deploy/kiln.workbench.plist.example`, `app.cityloom.kiln.workbench` |
| `scripts/build-gui.sh`, `just build-gui` | `scripts/build-workbench.sh`, `just build-workbench` |
| `GuiConfig`, "the Kiln GUI" in comments and docs | `WorkbenchConfig`, "the Kiln workbench" |

No fallback to the old names. `docs/coordinator.md` gets the upgrade steps: stop the old service, rename the config,
point `static_dir` at `crates/kiln-workbench/dist`, rebuild, load the new plist.

## Checks

`just check`, with the same number of tests passing before and after; `just policy-test` is unaffected. The built
page is opened from `kiln-workbench` on a fixture database.

## Left to the builder

Order of the moves, and how tests that read file paths are rewritten (failing first).
