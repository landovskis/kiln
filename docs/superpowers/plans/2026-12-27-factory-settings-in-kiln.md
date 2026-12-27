# Factory Settings in Kiln (Phase 1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Kiln runs intake, deploy and merge against CityLoom's current `main`, with its settings, prompts and merge scripts held in the Kiln repository.

**Architecture:** `kiln.toml` names a `factory_dir` per repository; `config::load` reads `config.json` from it, and `Config::factory_dir` is where every prompt and merge script is found. Merge moves from Cargo to Bazel.

**Tech Stack:** Rust workspace (`kiln-runtime`), Python 3 standard library scripts, `just`.

**Spec:** `docs/superpowers/specs/2026-12-27-factory-settings-in-kiln-design.md`

## Global Constraints

- Test-driven: write the failing test first, and watch it fail.
- `just check` passes; CI runs with `RUSTFLAGS=-D warnings`. No new dependencies.
- Kiln reads nothing under `.claude/agents/` of the served repository, and no `.claude/factory/config.json`.
- No fallback to the served repository's files.
- `.github/issue-flow.json` is still read from the served checkout.
- Out of scope (phase 2): `scripts/factory/`, `gate.py` and its callers in `gates/`, the sandbox's `provision.sh`, `import_rules`, the planner's Cargo rules. Do not change them.
- "Served files" below are read with `git -C <cityloom checkout> show <rev>:<path>`. Removed files are at `14399bb4^`; current ones at `origin/main`.
- Commit messages end with `Co-Authored-By: Claude Sonnet 5.6 <noreply@anthropic.com>`.

## Review Focus

- A stale `.claude/factory/config.json` left in a checkout, saying something else: it is ignored (Task 1).
- A `factory_dir` that reaches into a checkout through a symlink: refused (Task 1).
- `batch.py` started where there is no `scripts/ci/`: exit 2 `REFUSED`, never exit 1, which means "no" (Task 3).
- A factory PR that needs preparation while the gates are still Cargo: it is handed back naming the gate, never merged (Task 4).
- A batch whose bump touches another line of `version.bzl`: stopped at step 4.3 (Task 5).

---

### Task 1: `factory_dir`

**Files:**
- Modify: `crates/kiln-runtime/src/config/mod.rs` (`Config`, `RawToml`, `RawProductRepo`, `load` at ~1420)
- Modify: `crates/kiln-runtime/src/shared/testutil.rs` (`config()`, new helper)
- Modify: tests that write `.claude/factory/config.json`: `main.rs`, `loops/mod.rs`, `linear/team_projects.rs`, `git/repos.rs`, `intake/triage_cmd.rs`, `implement/cmd.rs`, `config/mod.rs`
- Create: `factory/cityloom/config.json` (served file `14399bb4^:.claude/factory/config.json`, verbatim)
- Modify: `deploy/kiln.example.toml`

**Interfaces:**
- Produces: `Config::factory_dir: PathBuf` (absolute, canonical). `load(root: &Path, kiln_toml: &Path) -> Result<Config, Vec<String>>` unchanged in signature. In testutil: `pub fn factory_fixture(dir: &Path, config_json: &str) -> PathBuf` (writes `<dir>/factory/config.json`, returns that folder) and `pub fn committed_factory() -> PathBuf` (`factory/cityloom` of this repository).

The key is top-level `factory_dir` without a `[workspace]`, and `factory_dir` on each `[[products.repos]]` with one. With a `[workspace]`, the repository of `root` comes from `git::repos::repo_of_root(&workspace.dir, root)`, so `load` parses `kiln.toml` before it reads `config.json`.

- [ ] **Step 1: Write the failing tests** in `config/mod.rs`:
  - `config_json_is_read_from_factory_dir_not_the_checkout`: the checkout's `.claude/factory/config.json` has `"inFlight": 9`, the folder's has `5`; assert `cfg.caps_in_flight == 5`.
  - `a_missing_factory_dir_is_refused_by_name`: problems contain `factory_dir is missing`.
  - `a_relative_factory_dir_is_refused`: `factory_dir = "factory"` gives `factory_dir must be an absolute path`.
  - `a_factory_dir_that_is_not_a_folder_is_refused`: `is not a folder`.
  - `a_factory_dir_inside_a_checkout_is_refused`: inside `root`, inside the workspace dir, and a symlink outside pointing inside; each gives `is inside a checkout`.
  - `a_workspace_takes_factory_dir_from_the_repo_of_the_root`: two repos with different folders; loading each clone reads its own. A repo without the key gives a problem holding `factory_dir` and the repository's name.
- [ ] **Step 2:** `cargo test -p kiln-runtime factory_dir` — expected: FAIL (does not compile: no `factory_dir` field).
- [ ] **Step 3: Implement** in `load`. Compare canonical paths against `root`, the workspace dir and the worktrees folder.
- [ ] **Step 4: Move the other tests** to `factory_fixture` plus a `factory_dir` line in their TOML, and copy `config.json` into `factory/cityloom/`. Gate tests keep `committed_root()`.
- [ ] **Step 5:** Add `factory_dir` with a one-line comment to both places in `deploy/kiln.example.toml`, and change its two comments that name `.claude/factory/config.json`.
- [ ] **Step 6:** `cargo test --workspace` — expected: PASS.
- [ ] **Step 7:** Commit: `feat(config)!: read the factory's config.json from factory_dir`.

### Task 2: Prompts from `factory_dir`

**Files:**
- Create: `factory/cityloom/agents/{triage,planner,test-writer,implement,reviewer,writer,product-owner,evidence-check,resolve,merge}.md` from `14399bb4^:.claude/agents/`, verbatim; `ideate.md` from `deploy/ideate.agent.example.md`
- Modify: `intake/triage_cmd.rs` (`AGENT_FILE`, `read_texts`), `intake/pass.rs` (`PLANNER_FILE`), `implement/real.rs`, `implement/real/code.rs`, `implement/real/owner.rs`, `ideate/mod.rs`, `loops/ideate.rs` (all under `crates/kiln-runtime/src/`)

**Interfaces:**
- Consumes: `Config::factory_dir`, `testutil::committed_factory()`.
- Produces: `pub(crate) fn read_texts(factory_dir: &Path, root: &Path) -> Result<Texts, String>`; every agent path is `factory_dir.join("agents/<name>.md")`.

- [ ] **Step 1: Write the failing tests:**
  - `triage_cmd`: `the_prompt_comes_from_factory_dir_and_issue_flow_from_the_checkout`: both have `triage.md` with different text; assert the folder's text and the checkout's `run`.
  - `triage_cmd`: `the_committed_triage_prompt_names_nothing_that_was_removed`: the text of `committed_factory().join("agents/triage.md")` contains none of `.claude/factory`, `gate.py`, and contains `**docs**`, `**tests**`, `**code**`.
  - In `implement/real.rs`, `ideate` and `intake/pass.rs`, change the existing tests that write `.claude/agents/*.md` under the root to write them under the folder.
- [ ] **Step 2:** `cargo test -p kiln-runtime` — expected: the changed and new tests FAIL.
- [ ] **Step 3: Implement** the path changes.
- [ ] **Step 4: Edit `triage.md`:** replace the pointer to `.claude/factory/README.md` with that file's **Three flows** text (`14399bb4^`), and state each `gate.py` mention as the rule it enforces (for `SITE_CONFIGURATION`: `docusaurus.config.ts`, `package.json`, `website/src/`).
- [ ] **Step 5:** `cargo test --workspace` — expected: PASS.
- [ ] **Step 6:** Commit: `feat(stations): read the station prompts from factory_dir`.

### Task 3: The merge scripts

**Files:**
- Create: `factory/cityloom/scripts/batch.py` (from `origin/main:scripts/batch.py`), `app_token.py` (from `origin/main:scripts/app_token.py`)
- Create: `factory/cityloom/scripts/test_batch.py`, `test_app_token.py` (from the same place)
- Create: `factory/cityloom/scripts/testdata/checkout/scripts/ci/{ci_changes.py,spec-map.json}` (`origin/main`, verbatim)
- Modify: `justfile` (`test` recipe)

**Interfaces:**
- Produces: both scripts take the served checkout from the working directory. `batch.py` commands: `conflicts --repo --ours --theirs`, `merge --repo --head --message`, `level --repo --base --head --body-file`, `bump --repo --base --level...`, `past-conflict --repo --main --head --reviewed...`; output and exit codes as `scripts/factory/batch.py`. `app_token.py` prints the token.

- [ ] **Step 1:** Copy the tests and fixtures. Add to `test_batch.py`: `test_conflicts_names_the_real_paths_and_prints_clean_without_one`, `test_a_version_only_conflict_is_clean`, the `past-conflict` tests from the history of `scripts/factory` (`git log -S past_conflict`, or written from its docstring: a branch that merged a real conflict is named; one that did not prints as the original does), and `test_without_scripts_ci_it_is_refused` (run `batch.py` as a subprocess in an empty folder: exit 2, stdout starts `REFUSED`).
- [ ] **Step 2:** Add to the `test` recipe: `cd factory/cityloom/scripts/testdata/checkout && python3 -B -m unittest discover -s ../.. -p 'test_*.py'`. Run `just test` — expected: FAIL (no `batch.py`).
- [ ] **Step 3: Implement.** `batch.py`: import `ci_changes` from `Path.cwd() / "scripts" / "ci"`, refusing on `ImportError`; add `conflicts` and `past-conflict` from `scripts/factory/batch.py` over this file's `_trial`. `app_token.py`: the root is `Path.cwd()`, read when called.
- [ ] **Step 4:** `just test` — expected: PASS.
- [ ] **Step 5:** Commit: `feat(factory): carry CityLoom's batch and App token scripts`.

### Task 4: Run the scripts from `factory_dir`

**Files:**
- Modify: `merge/batch_cmd.rs`, `merge/integrate.rs`, `merge/pass.rs`, `loops/mod.rs` (~282), `implement/cmd.rs` (~361, ~487), `main.rs` and `git/write.rs` (tests)
- Test: `merge/batch_cmd.rs`, `merge/real.rs`

**Interfaces:**
- Consumes: `Config::factory_dir`, the scripts of Task 3.
- Produces: `pub struct BatchPy<'a> { pub shell: &'a dyn Shell, pub scripts_dir: PathBuf, pub checkout: PathBuf }`; `scripts_dir` is `factory_dir.join("scripts")`, `checkout` the main checkout, and every command's `cwd` is `checkout`. `app_token()` runs `app_token.py` with no argument.

`gates/cmd_accept.rs` keeps its own `batch.py` path (phase 2).

- [ ] **Step 1: Write the failing tests:**
  - `batch_py_runs_from_the_factory_folder_in_the_main_checkout`: `args[0] == "/f/scripts/batch.py"`, `cwd == Some("/m")`, for `conflicts`, `level`, `merge`, `bump`.
  - `the_token_comes_from_app_token_py`: `args == ["/f/scripts/app_token.py"]`; a failure's message starts `app_token.py failed`.
  - In `loops/mod.rs`: merge is refused, naming the path, when `factory_dir/scripts/batch.py` is missing, and not when only the checkout lacks `.claude/factory/`.
  - In `merge/real.rs`: `a_gate_that_cannot_run_hands_the_pr_back` (gates answer `GateState::Error("no gate.py")`; assert `PrepOutcome::HandedBack` holding `the gate could not run`). This one pins existing behaviour and passes at once.
- [ ] **Step 2:** `cargo test -p kiln-runtime batch_` — expected: FAIL to compile.
- [ ] **Step 3: Implement**, and update the fake shells' command lines (`python3 /f/scripts/batch.py …`).
- [ ] **Step 4:** `cargo test --workspace` — expected: PASS.
- [ ] **Step 5:** Commit: `feat(merge): run the scripts Kiln carries`.

### Task 5: Merge under Bazel

**Files:**
- Modify: `merge/integrate.rs` (`VERSION_FILES` :41, `version_diff_ok` :224, `raise_version` :423, step 5.3 and 5.4 ~:878)
- Create: `merge/testdata/bazel-test-failure.log`, `merge/testdata/bazel-compile-error.log`
- Modify: `docs/coordinator.md` (merge section)

**Interfaces:**
- Produces: `const VERSION_FILE: &str = "version.bzl";` `version_diff_ok(numstat, diff)` keeps its signature.

- [ ] **Step 1: Capture the fixtures** in a throwaway worktree of the served repository: make one test fail and run `just test-host --config=ci <that crate's folder>`; then break one line so it does not compile and run it again. Save both outputs, with home paths replaced by `/w`. Remove the worktree.
- [ ] **Step 2: Write the failing tests:**
  - `version_diff_ok_accepts_only_the_version_line_of_version_bzl`: accepts `""` and `1\t1\tversion.bzl` with `-VERSION = "0.37.0"` / `+VERSION = "0.38.0"`; refuses `2\t2\tversion.bzl`, `1\t1\tCargo.lock`, and a `-NAME = "x"` / `+NAME = "y"` diff.
  - `the_bump_commits_version_bzl_alone_and_runs_no_cargo`: the commit ends `-- version.bzl`; no command's program is `cargo`.
  - `merge_runs_the_bazel_recipes`: in order `just test-host --config=ci`, `just test-wasm --config=ci`, `just format-check`; the first two have `DATABASE_URL`; none has `RUSTFLAGS`.
  - `a_failed_host_test_skips_the_wasm_tests_but_not_the_format_check`.
  - `a_captured_bazel_failure_is_red`: each fixture as `test-host`'s output with status 1 gives `Progress::Red`; the test one names the failed test.
- [ ] **Step 3:** `cargo test -p kiln-runtime merge::integrate` — expected: FAIL.
- [ ] **Step 4: Implement.** Delete the `cargo update`. A red or stopped report names the recipe that failed (`just test-host`, `just test-wasm`, `just format-check`). If a fixture is not read as red, extend `LOCAL_FAILURE` in `merge/ci.rs` for the line the fixture shows.
- [ ] **Step 5:** Update the existing tests that fake `just test` or `cargo update`, and the merge section of `docs/coordinator.md`.
- [ ] **Step 6:** `just check` — expected: PASS.
- [ ] **Step 7:** Commit: `feat(merge)!: integrate a Bazel repository`.

### Task 6: Guide and live check

**Files:**
- Modify: `docs/coordinator.md` (Set up, and every mention of `.claude/factory/config.json` and `factory.py token`), `CLAUDE.md` (the Layout paragraph)

- [ ] **Step 1:** Describe `factory_dir` and the `factory/` folder. `export GH_TOKEN=$(python3 <factory_dir>/scripts/app_token.py)` is run from the served checkout.
- [ ] **Step 2:** `grep -rn '\.claude/factory/config.json' docs deploy CLAUDE.md` — expected: no hit outside `docs/superpowers/`.
- [ ] **Step 3:** `just check` — expected: PASS. Commit: `docs: the factory folder`.
- [ ] **Step 4: Dry runs** with a copy of the operator's `kiln.toml` that adds `factory_dir`: `kiln-runtime daemon check` ends `All local checks passed.`; `merge once --dry-run` and `deploy once --dry-run` report without an error.
- [ ] **Step 5: Stop and ask the operator** before editing `~/.config/kiln/kiln.toml` or starting the daemon. The edit: `factory_dir` under `[[products.repos]]`; `enabled = false` under `[plan]`, `[implement]`, `[ideate]`; keep `[implement.sonar]`. Then rebuild the binary and the proxy image, start, and read one pass of each loop.
