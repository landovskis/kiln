# Structure kiln like cityloom

Date: 2026-12-13. Status: waiting for approval.

## Intent

Lay kiln out the way cityloom is laid out, on disk and inside the repository, including the `kiln` crate grouped by feature
folders. Kiln was extracted from cityloom's `.claude/factory/coordinator` and still has the shape of a subfolder.

## Goals

- `~/src/kiln/main` is the checkout and `~/src/kiln/worktrees` holds worktrees, as in `~/src/cityloom`.
- A root Cargo workspace with every crate in `crates/`.
- `crates/kiln/src` grouped by feature, not 68 loose files.
- The project files cityloom has and kiln needs: `justfile`, `CLAUDE.md`, `rustfmt.toml`, `docs/`, GitHub Actions CI.
- The same tests pass before and after.

## Non-goals

- No behaviour change: no change to what any command does, reads or writes.
- No splitting of large files (`integrate.rs`, `main.rs` and others stay whole).
- No dependency guard between folders (cityloom's `dependency_guard.rs`). The folders depend on each other in cycles today.
- No fix for the Python gates not running on their own: they expect to sit in cityloom's `.claude/factory/`.
- No MVVM layers inside `crates/kiln`.
- No change to cityloom.

## Constraints

- Moves use `git mv`, so history follows each file.
- No installed Kiln service was found (no launch agent, no `~/.config/kiln`, no running process), so only the example
  files need new paths.
- Paths that Kiln reads in the repository it serves (`.claude/factory/...`, `/opt/kiln/main/...`) do not change.
- The `target/` folder was built at `~/src/kiln-extract/kiln`, and compiled tests still look there (`env!("CARGO_MANIFEST_DIR")`).
  Before any move, `cargo test` reports 25 failures for this reason; with an empty target folder all tests pass
  (1712 + 11 + 579 + 191 + 15 + 78 = 2586 passed, 1 ignored). Run `cargo clean` after every folder move.
- `testutil::committed_root` keeps a symlink under `$TMPDIR` and never replaces it, so a stale one breaks tests after a move.

## Approaches

1. **Move files only**: `crates/`, `scripts/factory/`, `deploy/`. Smallest diff; leaves kiln without CI or project files.
2. **Option 1 plus project files and CI.** Still leaves the `kiln` crate flat.
3. **Option 2 plus the `kiln` crate grouped by feature.** Largest diff. **Chosen**, because it is the closest to cityloom.

## Folder on disk

`~/src/kiln/kiln` is renamed to `~/src/kiln/main`, and `~/src/kiln/worktrees` is created. A Claude session or editor open on
the old path has to be reopened.

## Repository layout

```
Cargo.toml  Cargo.lock  justfile  rustfmt.toml  CLAUDE.md  README.md  .gitignore
crates/     kiln  kiln-api  kiln-core  kiln-gui  kiln-gui-bin  kiln-gui-server
scripts/    build-gui.sh
            factory/   *.py  capture-app.sh  config.json  owners.json  README.md
deploy/     *.plist.example  kiln.example.toml  kiln-gui.example.toml  cloudflared.example.yml
docs/       coordinator.md  superpowers/
.github/    workflows/ci.yml  dependabot.yml
```

- Today's root `README.md` (the factory) moves to `scripts/factory/README.md`; `coordinator/README.md` becomes
  `docs/coordinator.md`. The new root `README.md` is short: what kiln is, the layout, the commands.
- Path references that follow the move: `include_str!` and `CARGO_MANIFEST_DIR` paths in tests, `build-gui.sh`, `.gitignore`,
  relative links in the Markdown files.
- `committed_root` links to `scripts/factory`, and puts the checkout's path into the temporary folder's name, so two checkouts testing at
  once do not share a link.

## The `kiln` crate

One folder per feature under `crates/kiln/src`. `main.rs` stays at the root. Inside a folder a file drops the folder's prefix
(`deploy_pass.rs` becomes `deploy/pass.rs`). A file with the folder's own name becomes its `mod.rs`.

| Folder | Files (old names) |
| --- | --- |
| `intake/` | `intake_pass`, `intake_queue`, `triage_cmd` |
| `implement/` | `implement_cmd`, `implement_pass/`, `implement_gh`, `implement_real` with its `_code` and `_owner` children, `import`, `import_modes`, `evidence`, `evidence_app`, `workspace` |
| `merge/` | `merge_pass`, `merge_github`, `merge_real`, `merge_station`, `integrate`, `batch_cmd`, `sonar` |
| `deploy/` | `deploy_pass`, `deploy_github`, `site`, `cleanup` |
| `gates/` | `gate_cmd`, `gate_cmd_accept`, `gate_cmd_sandbox`, `gate_sandbox`, `faults_gate` |
| `sandbox/` | `sandbox` (as `mod.rs`), `net`, `runner`, `runner_owner`, `runner_provision`, `runner_scan`, `runner_testkit`, `selfcheck`, `claude_cmd`, `source_repo` |
| `git/` | `git_host`, `gitfacts`, `github`, `github_write` with its `_owner` child, `repos` |
| `linear/` | `linear` (as `mod.rs`), `write`, `projects`, `team_projects`, `plan_routing` |
| `store/` | `store` (as `mod.rs`), `store_daemon`, `store_loops`, `store_status` |
| `loops/` | `loops` (as `mod.rs`), `loops_work` |
| `daemon/` | what is there, plus `daemon_cmd`, `daemon_equivalence_tests` |
| `shadow/` | `shadow` (as `mod.rs`), `status` |
| `config/` | `config` (as `mod.rs`), `config_daemon` |
| `shared/` | `shell`, `lock`, `source`, `bgstep`, `testutil` |

- The code changes are `mod` declarations, `use` paths, and visibility only where the compiler asks for it (`pub(crate)` at most).
- Children that were reached with `#[path]` move to ordinary submodule files, staying children of the same parent.
- `crates/kiln/CLAUDE.md` says what each folder holds. New code goes in the folder of its feature.

## Project files

- `justfile`: `test`, `lint` (`cargo clippy --all-targets -- -D warnings`), `build-gui`, `format`, `format-check`, `check` (all of them), in cityloom's style.
- `rustfmt.toml`: cityloom's (`max_width = 160`, `use_small_heuristics = "Max"`). The code is in the default style today, so
  this reformats about 6000 places. It is a commit of its own, after the moves.
- `CLAUDE.md`: layout, commands, conventions, taken from what is true of kiln.
- `.github/workflows/ci.yml`: on pull requests and pushes to `main`, `just format-check`, `just lint`, `just test` with
  `RUSTFLAGS=-D warnings`, and a wasm build of `kiln-gui`. Actions pinned to a commit. One workflow, as there is no deploy.
  The tests need `git`, `procps` and `lsof`, and a container needs `--init` (as cityloom's job for this code had). Clippy
  ran on this code in cityloom and passes today.
- `.github/dependabot.yml`: Cargo and GitHub Actions.

## Order and checks

1. Rename the folder, `cargo clean`, record the passing test names.
2. On a branch in `../worktrees/`, one commit each: this document; the repository layout; the `kiln` crate folders (one
   commit per folder); project files and CI; the reformat.
3. After each move commit: `cargo test --workspace` with no warnings, and `cargo fmt --check`.
4. At the end: the same number of tests, the same names apart from module paths; `build-gui.sh` builds; the CI steps also pass
   in a Linux container, since only macOS has run these tests here.

Nothing is pushed without asking. The local `main` has an unpushed `cookie` 0.18.4 commit that duplicates the open pull request
landovskis/kiln#1; the branch keeps the commit, so that pull request can be closed once the branch is merged.

## Left to the builder

Exact `use` rewrites, the wording of `README.md` and `CLAUDE.md`, the recipes' shell, the CI toolchain setup.
