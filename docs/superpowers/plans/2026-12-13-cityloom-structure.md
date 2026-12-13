# Structure Kiln Like CityLoom Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Lay kiln out like cityloom, on disk and in the repository, with no behaviour change.

**Architecture:** Rename the checkout to `kiln/main` and work on a branch in `kiln/worktrees/`. `git mv` the workspace to the root
(`crates/`), then group `crates/kiln/src` into feature folders, then add project files, then reformat.

**Tech Stack:** Rust 1.99 (edition 2024), Cargo workspace, trunk 0.22, just 1.59, GitHub Actions.

**Spec:** `docs/superpowers/specs/2026-12-13-cityloom-structure-design.md`

## Global Constraints

- No change to what any command does, reads or writes. No file is split. No dependency guard. No change to cityloom.
- Every move uses `git mv`.
- Paths read in the served repository (`.claude/factory/...`, `/opt/kiln/main/...`) do not change.
- Visibility changes only where the compiler asks, `pub(crate)` at most.
- `cargo test --workspace` passes with `RUSTFLAGS=-D warnings` after every commit.
- Baseline: 2586 passed, 1 ignored.
- Nothing is pushed without asking the user.
- Commit messages end with `Co-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>`.

## Review Focus

1. A test re-runs its own binary with a module path and `--exact`; after a rename the child runs 0 tests and the parent may still pass (Task 2).
2. A moved file is no longer declared with `mod`: its tests vanish without an error (name comparison, Tasks 3, 4, 7).
3. `target/` built at an old path makes `env!("CARGO_MANIFEST_DIR")` tests fail: `cargo clean` after a folder rename (Task 1).
4. Tests running in `main` and in a worktree at once must not share the `committed_root` link (Task 3).
5. Tests that pass on macOS fail on Linux (Task 7).

---

### Task 1: Folders, branch, baseline

**Files:** `~/src/kiln/kiln` → `~/src/kiln/main`; create `~/src/kiln/worktrees/`.

- [ ] **Step 1:** `mv ~/src/kiln/kiln ~/src/kiln/main && mkdir ~/src/kiln/worktrees`
- [ ] **Step 2:** `cd ~/src/kiln/main/coordinator && cargo clean && rm -rf "$TMPDIR"/kiln-committed-root-*`
- [ ] **Step 3:** `git -C ~/src/kiln/main worktree add ~/src/kiln/worktrees/cityloom-structure -b cityloom-structure`, then move the untracked `docs/` from `main` into the worktree.
- [ ] **Step 4:** In the worktree's `coordinator/`, run `cargo test --workspace`. Expected: 2586 passed, 1 ignored, 0 failed.
- [ ] **Step 5:** Record the names: `cargo test --workspace -- --list 2>/dev/null | grep ': test$' | sed 's/: test$//; s/.*:://' | sort > ~/src/kiln/worktrees/baseline-names.txt`. Expected: 2587 lines.
- [ ] **Step 6:** Commit `docs/` ("docs: design and plan for the cityloom structure").

### Task 2: Self-re-running tests prove their child ran

**Files:** Modify, under `coordinator/kiln/src/`: `daemon_cmd.rs` (~1940), `daemon_equivalence_tests.rs` (~972), `lock.rs` (~137), `sandbox.rs` (~636), `daemon/shutdown.rs` (~105).

**Produces:** each parent asserts that the child's stdout contains `running 1 test`, so a wrong module path fails.

- [ ] **Step 1:** Add the assertion at all five sites (capture stdout where it is not captured; keep what each test already asserts).
- [ ] **Step 2:** Prove it bites: change one path string to a wrong name, run that test, expect FAIL; restore it.
- [ ] **Step 3:** `cargo test -p kiln`. Expected: all pass. Commit ("test: a re-run test proves its child ran").

### Task 3: Repository layout

**Files (all `git mv`):**

| From | To |
| --- | --- |
| `coordinator/{Cargo.toml,Cargo.lock}` | `./` |
| `coordinator/{kiln,kiln-api,kiln-core,kiln-gui,kiln-gui-bin,kiln-gui-server}` | `crates/` |
| `coordinator/build-gui.sh` | `scripts/` |
| `*.py`, `capture-app.sh`, `config.json`, `owners.json`, `README.md` (root) | `scripts/factory/` |
| `coordinator/*.plist.example`, `coordinator/{kiln,kiln-gui,cloudflared}.example.*` | `deploy/` |
| `coordinator/README.md` | `docs/coordinator.md` |

- Modify: `Cargo.toml` (`members = ["crates/*"]`), `.gitignore` (`target/`, `crates/kiln-gui/dist/`), `scripts/build-gui.sh`
  (`cd "$(dirname "$0")/../crates/kiln-gui"`), `deploy/kiln.example.toml` and `deploy/kiln-gui.example.toml` (paths under `crates/`).
- Create: `README.md` (what kiln is, the layout, links to the two moved READMEs).

**Interfaces:** `testutil::committed_root() -> PathBuf` keeps its signature. It links `.claude/factory` to `<top>/scripts/factory`,
and its folder name is `kiln-committed-root-{pid / 100_000}-{hash of the canonical link target}`.

- [ ] **Step 1:** Move the files and edit `Cargo.toml`, `.gitignore`.
- [ ] **Step 2:** Add in `crates/kiln/src/testutil.rs`:

```rust
#[test]
fn committed_root_links_this_checkout() {
    let factory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/factory").canonicalize().unwrap();
    let root = committed_root();
    assert_eq!(root.join(".claude/factory").canonicalize().unwrap(), factory);
    let mut hasher = DefaultHasher::new();
    factory.hash(&mut hasher);
    assert!(root.to_str().unwrap().ends_with(&format!("-{:x}", hasher.finish())));
}
```

- [ ] **Step 3:** `cargo test -p kiln committed_root_links`. Expected: FAIL. Then change `committed_root` as above; expected: PASS.
- [ ] **Step 4:** Fix the remaining paths: `main.rs` (`../../scripts/factory/owners.json`), `kiln-core/src/import_check.rs`
  (`/../../scripts/factory/gate.py`), `daemon_cmd.rs` and `config.rs` (`../../deploy/<example>`), `kiln-gui-bin/src/lib.rs`
  (`../../../deploy/kiln-gui.example.toml`, `../../../scripts/build-gui.sh`, `../../../docs/coordinator.md`, `ends_with("crates/kiln-gui/dist")`).
- [ ] **Step 5:** Fix commands and relative links in `docs/coordinator.md` and `scripts/factory/README.md`
  (`coordinator/` as a folder of this repository; leave `.claude/factory/...` paths, which name the served repository).
- [ ] **Step 6:** `RUSTFLAGS="-D warnings" cargo test --workspace`; `./scripts/build-gui.sh`. Expected: 2587 passed, 1 ignored; `crates/kiln-gui/dist/index.html` exists.
- [ ] **Step 7:** Compare names with the baseline (Task 1, Step 5 command): the only difference is `committed_root_links_this_checkout`. Add it to `baseline-names.txt`.
- [ ] **Step 8:** Commit ("refactor: lay the repository out like cityloom").

### Task 4: Feature folders in the `kiln` crate

**Files:** all under `crates/kiln/src/`. Old → new (`X/mod` means `X/mod.rs`):

| Folder | Moves |
| --- | --- |
| `shared/` | `shell`, `lock`, `source`, `bgstep`, `testutil` (same names) |
| `config/` | `config`→`mod`, `config_daemon`→`daemon` |
| `store/` | `store`→`mod`, `store_daemon`→`daemon`, `store_loops`→`loops`, `store_status`→`status` |
| `linear/` | `linear`→`mod`, `write`, `projects`, `team_projects`, `plan_routing` |
| `git/` | `git_host`→`host`, `gitfacts`→`facts`, `github`, `github_write`→`write`, `github_write_owner`→`write/owner`, `repos` |
| `sandbox/` | `sandbox`→`mod`, `net` (stays), `runner`, `runner_owner`, `runner_provision`, `runner_scan`, `runner_testkit`, `selfcheck`, `claude_cmd`, `source_repo` |
| `gates/` | `gate_cmd`→`cmd`, `gate_cmd_accept`→`cmd_accept`, `gate_cmd_sandbox`→`cmd_sandbox`, `gate_sandbox`→`sandbox`, `faults_gate`→`faults` |
| `intake/` | `intake_pass`→`pass`, `intake_queue`→`queue`, `triage_cmd` |
| `implement/` | `implement_cmd`→`cmd`, `implement_pass(.rs, /)`→`pass(.rs, /)`, `implement_gh`→`gh`, `implement_real`→`real`, `implement_real_code`→`real/code`, `implement_real_owner`→`real/owner`, `import`, `import_modes`, `evidence`, `evidence_app`, `workspace` |
| `merge/` | `merge_pass`→`pass`, `merge_github`→`github`, `merge_real`→`real`, `merge_station`→`station`, `integrate`, `batch_cmd`, `sonar` |
| `deploy/` | `deploy_pass`→`pass`, `deploy_github`→`github`, `site`, `cleanup` |
| `loops/` | `loops`→`mod`, `loops_work`→`work` |
| `daemon/` | `daemon_cmd`→`cmd`, `daemon_equivalence_tests`→`equivalence_tests` |
| `shadow/` | `shadow`→`mod`, `status` |

**Interfaces:** `main.rs` declares one `mod` per folder; each `mod.rs` declares its files `pub(crate) mod`, keeping
`#[cfg(test)]` on `testutil`, `runner_testkit` and `equivalence_tests`. `#[path]` attributes are removed.

Do one folder per commit, in the table's order. For each folder:

- [ ] **Step 1:** `git mv` its files; update `mod` declarations and every `crate::` path to the moved modules.
- [ ] **Step 2:** Fix relative `include_str!` paths in moved files (one more `../`; `merge/github.rs` includes `github.rs`).
- [ ] **Step 3:** Update the re-run paths of Task 2 for moved modules (`shared::lock::tests::…`, `daemon::cmd::tests::…`,
  `daemon::equivalence_tests::…`; `sandbox::tests::…` and `daemon::shutdown::tests::…` do not change).
- [ ] **Step 4:** `RUSTFLAGS="-D warnings" cargo test --workspace && cargo fmt --all --check`. Expected: 2587 passed, 1 ignored, no diff.
- [ ] **Step 5:** Commit ("refactor(kiln): group <folder>").

After the last folder:

- [ ] **Step 6:** Compare names with `baseline-names.txt`. Expected: no difference. `ls crates/kiln/src/*.rs` shows only `main.rs`.

### Task 5: Project files and CI

**Files:** Create `justfile`, `CLAUDE.md`, `crates/kiln/CLAUDE.md`, `.github/workflows/ci.yml`, `.github/dependabot.yml`. Modify `docs/coordinator.md`.

- [ ] **Step 1:** `justfile` with a default recipe that lists, and: `test` (`cargo test --workspace`), `lint`
  (`cargo clippy --all-targets -- -D warnings`), `build-gui` (`./scripts/build-gui.sh`), `format` (`cargo fmt --all`),
  `format-check` (`cargo fmt --all --check`), `check: format-check lint test build-gui`. Run `just check`; expected: exit 0.
- [ ] **Step 2:** `CLAUDE.md` (layout, commands, conventions that are true of kiln) and `crates/kiln/CLAUDE.md` (the folder
  table: what each holds; new code goes in its feature's folder).
- [ ] **Step 3:** `ci.yml`: on `pull_request` and `push` to `main`; `permissions: contents: read`; one `ubuntu-26.04` job:
  install `lsof` if absent; `rustup toolchain install stable --profile minimal -c rustfmt,clippy` and
  `rustup target add wasm32-unknown-unknown`; then `just format-check`, `just lint`, `just test`,
  `cargo build --target wasm32-unknown-unknown -p kiln-gui`; `env: RUSTFLAGS: -D warnings`. Pins:
  `actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1` (v7.0.1),
  `Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0` (v2.9.3),
  `extractions/setup-just@53165ef7e734c5c07cb06b3c8e7b647c5aa16db3` (v4.0.0, `just-version: 1.59.0`).
- [ ] **Step 4:** `dependabot.yml`: weekly, `cargo` and `github-actions`, directory `/`.
- [ ] **Step 5:** In `docs/coordinator.md`, "Build and test" uses `just`, and the `Kiln` CI job sentence names `ci.yml`.
- [ ] **Step 6:** Commit ("chore: add cityloom's project files and CI").

### Task 6: cityloom's rustfmt style

**Files:** Create `rustfmt.toml`; reformatted `crates/**/*.rs`.

- [ ] **Step 1:** `rustfmt.toml`: `max_width = 160` and `use_small_heuristics = "Max"`.
- [ ] **Step 2:** `cargo fmt --all`, then `just check`. Expected: exit 0. A test that reads source text and now fails is reported, not weakened.
- [ ] **Step 3:** Commit, formatting only ("style: format with cityloom's rustfmt settings").

### Task 7: Verify

- [ ] **Step 1:** macOS: `just check` exits 0; names equal `baseline-names.txt`; `git status` is clean.
- [ ] **Step 2:** Linux: in a `rust:1.99-slim` container with `--init`, the worktree mounted read-only and copied inside,
  `apt-get install git procps lsof`, then `rustup component add clippy rustfmt` and run `cargo fmt --all --check`,
  `cargo clippy --all-targets -- -D warnings`, `RUSTFLAGS="-D warnings" cargo test --workspace`. Expected: exit 0.
  A failure that also happens at the Task 1 commit is reported to the user rather than fixed here.
- [ ] **Step 3:** Review the whole branch (`git diff main...cityloom-structure -M`), then ask the user before merging or pushing.
