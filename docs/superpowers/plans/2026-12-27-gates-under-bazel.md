# Gates, Sandbox and Prompts under Bazel Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Kiln plans and builds CityLoom `code` and `docs` issues again, with CityLoom built by Bazel only.

**Architecture:** The Python gates move into `factory/cityloom/scripts/` and drive Bazel, reading results from its build
event file. Dependencies are fetched with `main`'s build rules from files Kiln writes itself, into sandboxes started from
an image warmed from `main`.

**Tech Stack:** Rust (`kiln-runtime`), Python 3.11+ standard library with `unittest`, Bazel 9.4.0, Docker.

**Spec:** `docs/superpowers/specs/2026-12-27-gates-under-bazel-design.md`. Read it with this plan.

## Global Constraints

- Branch from `feat/factory-settings` (PR 63), or from `main` once it has merged.
- No Starlark, build script or other code of a branch runs while a gate or warm-image container has network access.
- No path in Kiln names `.claude/factory/`.
- The `tests` flow is off. Merge, deploy and intake change only as named here.
- Python: the scripts import the standard library only; type hints, `from __future__ import annotations`. Tests are
  `pytest` run through `uv`, checked with `ruff` (the user's rules). Task 3 sets this up in `just test` and `just lint`,
  and CI; where a later step says `unittest` or names a test, write it as a `pytest` test.
- Test-first: each new behaviour has a test seen to fail before the code.
- Rust checks: `just lint && just test`. Python tests run in `just test`. Tests that read CityLoom need
  `CITYLOOM_ROOT=<a checkout of main>`; run `just test` with it set before each commit that touches a path list.
- Commit messages end with the session's `Co-Authored-By` line. Pushing and opening a pull request, here or in CityLoom,
  wait for the user's yes.

## Review Focus

- Two jobs need the same missing warm image at once: one build, and neither starts from a half-made image (Task 11).
- The warm build fails or Kiln is interrupted: no image is tagged, and the next job builds again (Task 11).
- A test target times out or crashes: the gate fails; it is never counted as skipped or passed (Task 7).
- A test prints lines that look like libtest results while its target fails: the gate fails (Task 7).
- A branch is far behind `main`: its image is built from its base commit, and its fetch needs no extra host (Task 11).

## Files

| File (new unless it says) | Holds |
|---|---|
| `factory/cityloom/scripts/{gate,accept,rust_text}.py`, `capture-app.sh` | moved from `scripts/factory/`; `rust_text.py` is what `gate.py` used of `faults.py` |
| `factory/cityloom/scripts/ci.py` | binds `ci_changes` from the main checkout |
| `factory/cityloom/scripts/check_fetch.py` | the checker and writer of the fetch tree |
| `factory/cityloom/scripts/bazel_results.py` | the build event file and test logs |
| `factory/cityloom/scripts/test_*.py`, `testdata/bep/` | tests and recorded Bazel output |
| `crates/kiln-runtime/src/gates/warm_image.rs` | image key, build, pruning |
| `crates/kiln-runtime/src/gates/sandbox.rs` (changed) | factory mount, checked fetch |
| `crates/kiln-runtime/sandbox/{Dockerfile,build-image.sh,provision.sh,policy/data.json}` (changed) | Bazel toolchain |

---

### Task 1: Spike (throwaway), then stop

**Done** (commits 6a4d8fa, 2c05f9f, 1fc1a5c). Results: `specs/2026-12-27-gates-under-bazel-spike.md`.

Nothing from this task is merged except the recorded Bazel output and the notes.

**Files:**
- Create: `factory/cityloom/scripts/testdata/bep/{pass,fail,timeout,build-error,skipped,list,list-ignored}.json` with
  their `test.log` files beside them
- Create: `docs/superpowers/specs/2026-12-27-gates-under-bazel-spike.md`

Work in a scratch clone of CityLoom with the Task 2 change applied, in `debian:trixie-slim` containers on this host.
Downloads are several GB: ask the user before starting.

- [ ] **Step 1:** With the arm64 change, `bazel test --build_event_json_file=bep.json //crates/... //bazel:all` reports no
  skipped or incompatible test target.
- [ ] **Step 2:** In a fetch tree that is a separate folder, run
  `bazel fetch //... @crates//... @crates_web//... @crates_server//...`; close the network
  (`docker network disconnect`); run the tests in the clone with `--nofetch`, the fetch's `MODULE.bazel.lock` copied in.
  If it fails, repeat with the fetch tree checked out in the clone's own folder. Record which works.
- [ ] **Step 3:** Add one crates.io crate by `crate.spec` and repin. Fetch from `main`'s tree plus those two files; build
  offline.
- [ ] **Step 4:** Confirm Bazel's own sandboxing runs in the container and the store tests reach Postgres through
  `DATABASE_URL`. Record any flag needed.
- [ ] **Step 5:** Record the events and logs for each case of the file list above (cut to the events read; keep them
  under 100 KB each), and which target and test names they give.
- [ ] **Step 6:** Record time, peak memory and disk for: the warm image build, one red gate, one green gate. Commit a warm
  container with `docker commit` and time a job from it.
- [ ] **Step 7:** Commit the fixtures and notes. **Stop and report to the user.** If step 2 or 3 failed both ways, the
  design goes back for a decision; do not continue. If 4 CPUs and 8 GB do not suffice, say what does.

---

### Task 2: CityLoom builds on Linux arm64 (pull request in CityLoom)

**Files (in `landovskis/cityloom`):** `third_party/crates.MODULE.bazel`, `third_party/*.lock`, `MODULE.bazel`,
`MODULE.bazel.lock`, `bazel/BUILD.bazel`, `bazel/triples/BUILD.bazel`

- [ ] **Step 1:** Add `"aarch64-unknown-linux-gnu"` to `supported_platform_triples` of the three hubs.
- [ ] **Step 2:** Add the `aarch64-unknown-linux-musl` wasm-bindgen 0.2.130 archive (sha256 from the release's
  `.sha256sum`) to `MODULE.bazel`, and its toolchain (`cpu:aarch64`, `os:linux`) to `bazel/BUILD.bazel` and
  `register_toolchains`. Add `config_setting(name = "aarch64-unknown-linux-gnu")` (`cpu:aarch64`, `os:linux`,
  `:gnu`) to `bazel/triples/BUILD.bazel`; without it the server hub fails analysis.
- [ ] **Step 3:** `just repin`, then `just test-host --config=ci && just test-wasm --config=ci`. Expected: pass.
- [ ] **Step 4:** In an arm64 container, `bazel build --config=release-quick //crates/cityloom_editor:bindgen`. Expected:
  builds.
- [ ] **Step 5:** Commit; ask the user before pushing and opening the pull request. Tasks 11 onwards need it merged.

---

### Task 3: Gate scripts move to the factory folder, with tests

**Files:**
- Move: `scripts/factory/{gate.py,accept.py,faults.py,capture-app.sh}` → `factory/cityloom/scripts/`
- Delete: the rest of `scripts/factory/` (check first that nothing runs it: `grep -rn 'scripts/factory' --exclude-dir=target .`)
- Create: `factory/cityloom/scripts/{ci.py,test_gate.py,test_accept.py}`
- Modify: `crates/kiln-runtime/src/gates/{sandbox.rs,cmd.rs,cmd_accept.rs,cmd_sandbox.rs,faults.rs}`,
  `shared/testutil.rs`, `implement/evidence_app.rs` (where it names `capture-app.sh`), `deploy/` examples, `docs/coordinator.md`

**Interfaces:**
- Produces: `ci.bind(main: Path) -> None`, after which `ci.glob(pattern, path) -> bool` and `ci.rule_for(spec, path)`
  work; `gate.py <step> --main <main checkout> --repo ...`; in the sandbox
  `FACTORY_MOUNT = "/opt/kiln/factory"`, `GATE_PY = "/opt/kiln/factory/scripts/gate.py"`,
  `GateSandboxJob::factory: PathBuf`. Host commands run `<cfg.factory_dir>/scripts/{gate,batch}.py`.

- [ ] **Step 1: Write tests of the gates as they are**, before changing them, against a temporary git repository:
  `judge_red` (new failing, new passing, existing failing, gone, ignored), `judge_kept`, `newly_ignored`,
  `cfg_test_blocks`, `items_for_tests`, `Gate.docs` (guarded file, missing other language),
  `Gate.accept_scope` (allowed, protected, risky), `Gate.verdict`, `Gate.resolved` (a lost test, a changed guard, a
  conflict marker).
- [ ] **Step 2:** `just test`. Expected: the new tests pass on today's logic (`ci_changes` faked by a `testdata` copy).
- [ ] **Step 3: Write the failing tests** for the move. Rust: `gate_command_runs_the_factory_folders_gate` asserts
  `args[0] == "<factory_dir>/scripts/gate.py"` and `--main` is the main checkout; the sandbox test asserts a read-only
  mount at `/opt/kiln/factory` and `argv[1] == GATE_PY`. Python: `test_ci_comes_from_main_not_the_branch`.
- [ ] **Step 4:** `cargo test -p kiln-runtime gates`. Expected: FAIL on the old paths.
- [ ] **Step 5:** Move the files, add `ci.py`, change the callers.
- [ ] **Step 6:** `just lint && just test`. Expected: PASS;
  `grep -rn '\.claude/factory' crates factory` finds only prompts (Task 13).
- [ ] **Step 7:** Commit `refactor: the gate scripts live in the factory folder`.

---

### Task 4: The `tests` flow is off

**Files:** `crates/kiln-runtime/src/intake/{triage.rs,triage_cmd.rs,pass.rs}`, `implement/pass.rs`,
`gates/faults.rs`, `factory/cityloom/scripts/gate.py`, `rust_text.py` (from `faults.py`)

- [ ] **Step 1: Write the failing tests:**
  `a_tests_only_issue_is_returned_for_review` (triage reply `{"verdict":"feasible","flow":"tests"}` → the outcome of
  `needs-review`, comment containing `the tests flow is off`); `plan_refuses_a_tests_issue` and
  `implement_refuses_a_tests_issue` (no station runs; the issue gets the same comment once);
  Python `test_gate_has_no_tests_or_faults_step` (`main(["tests", ...])` exits 2 as an argparse error).
- [ ] **Step 2:** Run them. Expected: FAIL.
- [ ] **Step 3:** Implement. `Flow::Tests` and Kiln's code for it stay. From Python remove `tests`, `faults`, the proof
  classes and cargo-mutants; keep in `rust_text.py` only `code_mask`, `test_items`, `item_end`. Remove the Rust tests that
  script a passing faults gate for planning.
- [ ] **Step 4:** `just lint && just test`. Expected: PASS.
- [ ] **Step 5:** Commit `feat: the tests flow is off until it can prove tests under Bazel`.

---

### Task 5: Path lists that match CityLoom

**Files:** `factory/cityloom/scripts/{gate.py,accept.py}`, `crates/kiln-runtime/src/implement/import_check.rs`,
new `factory/cityloom/scripts/test_paths.py`

**Interfaces:**
- Produces: `GUARDED`, `RESOLVED_CHECKS`, `RED_ADDITIONS`, `VERSION_FILES = ("version.bzl",)`; `accept.PROTECTED`,
  `accept.RISKY`. `import_check.rs` holds the same `GUARDED` and `RED_ADDITIONS`.

- [ ] **Step 1: Write the failing tests:**
  `test_accept_refuses_an_account_change` (`crates/cityloom_account/src/lib.rs` → a problem naming accounts), and the
  same for `cityloom_share`, `cityloom_sync`, `cityloom_api`, `cityloom_worker`, `cityloom_store`,
  `crates/streets/cityloom_streetsmodel`, and `crates/cityloom_editor/BUILD.bazel`;
  `test_every_pattern_matches_a_file` (with `CITYLOOM_ROOT`: each entry of `GUARDED`, `PROTECTED`, `RISKY`,
  `RED_ADDITIONS` matches `git ls-files`, except those listed in `test_paths.MAY_BE_ABSENT`, which names
  `user.bazelrc`, `REPO.bazel`, `tools/**`, `.claude/**` and the catch-alls of dotfile kinds);
  `test_builder_dependencies_are_risky` (every `//crates/...` label in the model builder's `BUILD.bazel` is under a
  `RISKY` pattern); Rust `the_guarded_set_is_gate_pys` (the existing drift test, on the new lists).
- [ ] **Step 2:** Run. Expected: FAIL.
- [ ] **Step 3:** Set the lists as the spec's **Import rules** and **`accept.py`** sections give them.
  `bazel/slices.bzl` joins `RED_ADDITIONS`. `RESOLVED_CHECKS` gains the files the spec's gate table names.
- [ ] **Step 4:** `CITYLOOM_ROOT=... just test`. Expected: PASS.
- [ ] **Step 5:** Commit `fix: the guarded and risky paths follow CityLoom's crates`.

---

### Task 6: The checked fetch's checker

**Files:** Create `factory/cityloom/scripts/{check_fetch.py,test_check_fetch.py}`

**Interfaces:**
- Produces: `class Rejected(Exception)` (its text is the problem);
  `checked_module(base: str, branch: str) -> str`; `checked_lock(base: str, branch: str) -> str`;
  `forbidden(changed: list[tuple[str, str]]) -> list[str]` (git status letter, path);
  `drifted(out: Path) -> list[str]` (locks whose parsed values differ from what was written, kept in
  `<out>/.kiln-locks.json`), run as `check_fetch.py --verify <dir>`: exit 1 `FAIL fetch: ... run just repin`;
  command `check_fetch.py --repo <clone> --base <rev> --out <dir>`: writes `<dir>` as the base's tree with the checked
  dependency files, exit 0; exit 1 `FAIL fetch: <problem>`; exit 2 when it cannot read.

- [ ] **Step 1: Write the failing tests**, each asserting `Rejected` (or `forbidden` naming the path) unless it says:
  an added `crate.spec` with the allowed arguments → the output holds it, written by the checker;
  a changed statement outside `crate.spec`; an added `use_repo_rule`; `version = "1.0"` (not exact); `git=`; `path=`;
  an unknown argument; `version = X` (not a literal); `repositories = ["new_hub"]`; a `\r` anywhere;
  `'# x\r"""'` inside a spec's arguments; non-ASCII inside a spec value;
  a lock package from another registry; without checksum; a changed git entry; an unknown key or table; a fake
  `[[package]]` inside a TOML multiline string; a value holding `'`, `"` or a newline;
  an unchanged lock → the written lock parses equal to the base's;
  `forbidden`: `MODULE.bazel`, `bazel/crate.bzl`, `.bazelrc`, `.bazelversion`, `.bazelignore`, `REPO.bazel`,
  `third_party/BUILD.bazel`, `tools/bazel`, `user.bazelrc`, a new `x/y.bzl`; but not `bazel/slices.bzl`,
  a `BUILD.bazel` or a `.rs` file; an added or renamed `x/y.scl` is forbidden too. A crates.io package is refused
  when another lock or a base spec takes that name from git, or the module annotates it (`-` and `_` alike). With `CITYLOOM_ROOT`: `main`'s three locks and module file check against
  themselves. Also: a lock's root `direct-cargo-bazel-deps` with a changed dependency list is accepted; a second
  sourceless package, a root with a source or another version, or a root dependency naming no package is rejected;
  `package_alias = "a b"` or one starting with `-` is rejected; the written lock of `main`'s is byte for byte
  `main`'s (cargo's layout); `drifted` names a lock given one added package and ignores a re-laid-out one.
- [ ] **Step 2:** `just test`. Expected: FAIL, no module.
- [ ] **Step 3:** Implement. Compare `ast.dump` of each module with its `crate.spec` expression statements removed.
  The output is the base's text with its specs' line spans removed and specs generated from the parsed values inserted
  where the first was. Read locks with `tomllib`; validate every value by `re.fullmatch`; serialize anew. No byte of the
  branch is copied.
- [ ] **Step 4:** `just test`. Expected: PASS.
- [ ] **Step 5:** Commit `feat: the checker that writes the fetch's dependency files`.

---

### Task 7: Reading Bazel's results

**Files:** Create `factory/cityloom/scripts/{bazel_results.py,test_bazel_results.py}`; uses Task 1's fixtures

**Interfaces:**
- Produces: `@dataclass(frozen=True) class Target: label: str; status: str; log: Path | None` with status one of
  `passed, failed, not_built, skipped`;
  `read_events(events: Path, expected: set[str]) -> dict[str, Target]` (`expected`: the test labels from `bazel query`);
  `listed(target: Target) -> set[str]`; `results(target: Target) -> dict[str, str]` (`ok, failed, ignored`);
  test ids are `<label>::<name>`.

- [ ] **Step 1: Write the failing tests** over the fixtures: passing and failing targets give those statuses and names;
  `timeout` is `failed`; a build error is `not_built`; an incompatible target is `skipped`; a `failed` target whose log
  holds only `... ok` lines stays `failed` and gives a `<label>::(the target itself)` result `failed`; a target in the
  events with no result is `not_built`; a `passed` target with no readable log raises; an expected label missing from
  the events, or aborted `ANALYSIS_FAILURE` with no `targetKind` (`analysis-failure.json`), is `not_built`; an
  unexpected skipped library is not reported; `should-panic.json` and `should-panic-list.json` give the same name;
  `ignored.json` gives `ignored` with and without a reason; `abort.json` is `failed` with the target itself as the
  failed result.
- [ ] **Step 2:** Run. Expected: FAIL.
- [ ] **Step 3:** Implement against the recorded events. A target's status comes from the events, never from its log.
- [ ] **Step 4:** Run. Expected: PASS.
- [ ] **Step 5:** Commit `feat: read test results from Bazel's build event file`.

---

### Task 8: Red, green and resolved under Bazel

**Files:** `factory/cityloom/scripts/{gate.py,test_gate.py}`

**Interfaces:**
- Consumes: Tasks 5 and 7.
- Produces: `BAZEL_TARGETS = ("//crates/...", "//bazel:all")`; `WASM_TARGETS` (as `scripts/ci/bazel.sh`);
  `Gate._bazel_tests(*flags: str) -> dict[str, Target]`; an optional `gate.py --lockfile <file>`, under which
  `Gate` copies that file over `MODULE.bazel.lock` while it runs Bazel (the `just` recipes too) and puts the commit's
  back before it looks at the worktree or checks out another commit. `CARGO_TEST`, `WASM_BUILD`, the cargo parsers, `test_switches`
  and `_Resolution._switches_kept` are removed. `_ready` asks for `DATABASE_URL` as before.

- [ ] **Step 1: Write the failing tests** with a fake runner that writes recorded events:
  red lists base and head with `--test_arg=--list` and `--test_arg=--ignored`; the expected test labels come from
  `bazel query 'tests(//crates/... + //bazel:all)'`, and a label gone at head fails even with no test names; green
  lists before it runs tests; every Bazel command carries `--config=erase`; logs are read before the next Bazel run; a build error gives the "do not compile"
  problem; a skipped target fails red and green; green passes `--config=ci --config=erase`, then the wasm build with
  `--config=ci --platforms=//bazel/triples:wasm`, `just format-check`, `check-version.sh --unchanged`; both run
  `scripts/ci/bazel_complete.py` and report its failure; with `--lockfile`, Bazel sees that lock and the worktree is
  clean afterwards; exit 127 refuses;
  `resolved` reports a `BUILD.bazel` changed by more than the branch's change. With `CITYLOOM_ROOT`:
  `test_gate_targets_match_bazel_sh`.
- [ ] **Step 2:** Run. Expected: FAIL.
- [ ] **Step 3:** Implement as the spec's gate table. `Gate.red` and `Gate.green` keep their Playwright halves; the `rust`
  trigger is a change to `*.rs`, `BUILD.bazel`, `*.bzl` or `third_party/**`.
- [ ] **Step 4:** Run. Expected: PASS. Then by hand, in a CityLoom worktree with a failing test committed:
  `gate.py red --main <main> --repo <wt> --base origin/main`. Expected: `PASS red gate` naming it.
- [ ] **Step 5:** Commit `feat: the red, green and resolved gates run Bazel`.

---

### Task 9: Import rules

**Files:** `crates/kiln-runtime/src/implement/{import_rules.rs,import_modes.rs,import.rs,import_check.rs}`

**Interfaces:**
- Produces: `VERSION_MANIFEST = "version.bzl"`; `is_dependency_file(path: &str) -> bool` (replaces
  `is_manifest_or_lock`: `BUILD.bazel`, `third_party/crates.MODULE.bazel`, `third_party/*.lock`, `MODULE.bazel.lock`,
  `package.json`, `package-lock.json`); `is_string_entry_change(old: &str, new: &str) -> bool`;
  `is_red_change(path, old, new)` keeps its signature.

- [ ] **Step 1: Write the failing tests:** red accepts an added `        "//crates/cityloom_city:lib",` in a
  `BUILD.bazel` and an added `DEPENDS` entry, and refuses a third-party name, a removed line, `tags = [...]`, a new
  `BUILD.bazel`; the implementer may change a `BUILD.bazel` or `third_party/crates.MODULE.bazel` only when
  `## Dependencies` names it (a lock and `MODULE.bazel.lock` follow `crates.MODULE.bazel`); a `BUILD.bazel` change with
  a non-string line is refused; a change of `VERSION = "..."` is refused even when named.
- [ ] **Step 2:** `cargo test -p kiln-runtime import`. Expected: FAIL.
- [ ] **Step 3:** Implement; remove the Cargo manifest and lock predicates. A string entry is a line that, trimmed, is one
  double-quoted string with a trailing comma.
- [ ] **Step 4:** `just lint && just test`. Expected: PASS.
- [ ] **Step 5:** Commit `feat: import rules for Bazel's dependency files`.

---

### Task 10: The toolchain image and provisioning

**Files:** `crates/kiln-runtime/sandbox/{Dockerfile,build-image.sh,provision.sh}`, `sandbox/live_docker.rs`,
`docs/coordinator.md`

**Interfaces:**
- Produces: `build-image.sh <main checkout> <tag>` reading `.bazelversion` and the Playwright version; `bazel` on the
  image's PATH; `/opt/kiln/bazel-version` holding it. The sha256 of each pinned Bazel release is in the Dockerfile.

- [ ] **Step 1: Write the failing test** in `provision.sh`'s tests (live Docker, as the neighbouring ones):
  provisioning an image whose Bazel differs from `main`'s `.bazelversion` exits 69 saying to build the image again;
  a matching one succeeds with no `Cargo.lock` anywhere.
- [ ] **Step 2:** Run it. Expected: FAIL (`missing /opt/kiln/main/Cargo.lock`).
- [ ] **Step 3:** Change the three files as the spec's image section says. `provision.sh` requires
  `$MAIN_MOUNT/MODULE.bazel` and `/opt/kiln/factory/scripts/gate.py`, and keeps its symlink checks.
- [ ] **Step 4:** `build-image.sh <cityloom main> kiln-toolchain:3`, then the live test. Expected: PASS.
- [ ] **Step 5:** Commit `feat: the sandbox image carries Bazel, not Cargo`.

---

### Task 11: The warm image

**Files:** Create `crates/kiln-runtime/src/gates/warm_image.rs`; modify `sandbox/{mod.rs,docker.rs,policy/data.json}`,
`config/mod.rs`, `deploy/kiln.example.toml`

**Interfaces:**
- Consumes: Task 10's image; the layout Task 1 proved.
- Produces:
  `pub const KEY_PATHS: &[&str]` = `.bazelversion`, `.bazelrc`, `MODULE.bazel`, `bazel`, `third_party`,
  `package-lock.json`, `tests/e2e/package-lock.json`;
  `pub fn image_key(git: &GitHost, rev: &str, toolchain_image_id: &str) -> Result<String, String>`;
  `pub trait ImageStore { fn exists(&self, tag: &str) -> Result<bool, SandboxError>; fn commit(&self, sandbox: &str, tag: &str) -> Result<(), SandboxError>; fn tagged(&self, repo: &str) -> Result<Vec<String>, SandboxError>; fn remove_image(&self, tag: &str) -> Result<(), SandboxError>; }`;
  `pub fn ensure(sandbox: &dyn Sandbox, images: &dyn ImageStore, job: &WarmJob) -> Result<String, String>` returning
  `kiln-warm:<key>`, to pass as `SandboxSpec::image`.

- [ ] **Step 1: Write the failing tests** with fakes: the key changes with each `KEY_PATHS` entry and the toolchain
  image, not with a `.rs` file; `ensure` with the tag present creates no sandbox; otherwise the calls are create, set
  registries (the image's list), fetch, **set network none**, build, commit, remove; a failing fetch or build commits
  nothing and removes the sandbox; an interrupt commits nothing; two concurrent `ensure` calls for one key build once
  (a file lock in the state folder); after a build only the two last-used tags remain.
- [ ] **Step 2:** `cargo test -p kiln-runtime warm_image`. Expected: FAIL.
- [ ] **Step 3:** Implement. The fetch is Task 12's commands, all before the network closes; `~/.bazelrc` of the sandbox user sets
  `startup --output_base=<one path>`, used by the fetch tree and every clone. The build list is `bazel build --config=erase //crates/... //bazel:all`, the same with
  `--config=ci`, the wasm type-check, `--config=rustfmt //...`, `--config=release-wasm` of the two `bindgen` targets
  and `--config=erase` of the server and model builder, with the flags Task 1 recorded. `data.json` gains a list for
  this caller alone: `bcr.bazel.build`, `releases.bazel.build`, `static.rust-lang.org`, `github.com`,
  `release-assets.githubusercontent.com`, `objects.githubusercontent.com` and the gate registries, with the policy tests
  (`just policy-test`) asserting a gate caller is refused `bcr.bazel.build`.
- [ ] **Step 4:** `just lint && just test && just policy-test`. Expected: PASS.
- [ ] **Step 5:** Commit `feat: sandboxes start from an image warmed from main`.

---

### Task 12: Checked fetch in gates and stations

**Files:** `crates/kiln-runtime/src/gates/sandbox.rs`, `sandbox/runner_provision.rs`, `gates/cmd_sandbox.rs`

**Interfaces:**
- Consumes: `check_fetch.py` (Task 6), `warm_image::ensure` (Task 11).
- Produces: `pub(crate) fn fetch_dependencies(sandbox: &dyn Sandbox, name: &str, uid: u32, base: &str) -> Result<(), Stop>`;
  `BUILD_ENV`, `CARGO_HOME`, `RUSTUP_HOME` removed.

- [ ] **Step 1: Write the failing tests:** the job's sandbox is created from `ensure`'s tag for the job's base; the
  exec order is npm ci (as today), `check_fetch.py ... --out /work/fetch`, `bazel mod deps` and `check_fetch.py --verify /work/fetch` (prove live that
  this rewrites a stale lock and runs no crate's patch; if it does not, stop and report), then `bazel fetch ...` with
  workdir `/work/fetch`,
  (a failing `mod deps` or first `--verify` ends the job before any fetch, in stations too; a branch with a forgotten
  repin that adds a patched name is the repeatable live check, with a marker showing no patch ran),
  then `bazel build --nobuild` for rustfmt, wasm, release-wasm and every hub target (labels from `bazel query`,
  matched against `@crates[_web|_server]//:[A-Za-z0-9_.+-]+`, passed by `--target_pattern_file`), then
  `check_fetch.py --verify /work/fetch`, network none, then `common --nofetch` written to the user's home bazelrc, then the gate with
  `--lockfile /work/fetch/MODULE.bazel.lock`; a checker exit 1 ends the job with its
  `FAIL fetch:` line and exit 1; a `--verify` exit 1 ends the job with its line; no `bazel` runs
  with workdir `/work/repo` before the network is closed. Stations: same order; the implementer keeps the crate hosts
  and only Bazel is given the proxy (a `--repo_env` and `--host_jvm_args` rc in the station's home, not `HTTPS_PROXY`
  in the model's environment).
- [ ] **Step 2:** `cargo test -p kiln-runtime gates sandbox`. Expected: FAIL.
- [ ] **Step 3:** Implement, using the layout Task 1 proved for the fetch tree.
- [ ] **Step 4:** `just lint && just test`. Expected: PASS. Then a live `kiln gate-sandbox run` of red on the branch of
  Task 8 step 4, and one on a branch that adds a `use_repo_rule` to `MODULE.bazel`. Expected: `PASS red gate`; and
  `FAIL fetch:` naming the file, with nothing of the branch run.
- [ ] **Step 5:** Commit `feat: gates and stations fetch with main's build rules`.

---

### Task 13: Planner rules, prompts, station tools, evidence

**Files:** `crates/kiln-runtime/src/intake/pass.rs`, `sandbox/claude_cmd.rs`, `implement/{evidence.rs,evidence_app.rs}`,
`factory/cityloom/agents/*.md`, `factory/cityloom/scripts/capture-app.sh`, new `scripts/test_prompts.py`

**Interfaces:**
- Consumes: test ids `<label>::<name>` (Task 7).

- [ ] **Step 1: Write the failing tests:** `test_prompts.py`: no file of `agents/` holds `cargo `, `Cargo.`,
  `cargo-mutants`, `.claude/factory`, `## Faults` or `cityloom_server`. Rust: writing stations allow `Bash(bazel *)`
  and not `Bash(cargo *)`; a new test `//crates/x:unit::a::b` is captured by
  `bazel test //crates/x:unit --test_arg=a::b --test_arg=--exact`, and a name that is not `<label>::<path>` is a gap;
  `planner_instructions("A", Flow::Code, None)` contains `third_party/crates.MODULE.bazel` and no `Cargo`; `backend`
  classification in `evidence_app.rs` takes `crates/cityloom_api/`, `cityloom_store/`, `cityloom_worker/`.
- [ ] **Step 2:** Run. Expected: FAIL.
- [ ] **Step 3:** Rewrite `PLANNER_RED_RULES` to the spec's **Planner rules** bullet; revise each prompt, command for
  command: `cargo check -p <c>` → `bazel build //crates/<c>/...`, `cargo test <name>` →
  `bazel test <label> --test_arg=<name>`, `just test` → `just test-host --config=ci && just test-wasm --config=ci`,
  the version line → `VERSION` in `version.bzl`, manifests → the dependency files of Task 9. `capture-app.sh` uses
  `just build` and `just server` and starts `target/e2e/cityloom_api`.
- [ ] **Step 4:** `just lint && just test`. Expected: PASS. Read each revised prompt once against CityLoom's `justfile`.
- [ ] **Step 5:** Commit `feat: the stations work CityLoom with Bazel`.

---

### Task 14: Enable and prove

**Files:** the operator's `kiln.toml` (not in git), `docs/coordinator.md`

Each loop acts on real issues and pull requests: ask the user before each step's live run.

- [ ] **Step 1:** Document the warm image, its disk use (20 GB an image, two kept, up to 11 GB a running job) and the sandbox sizes in `docs/coordinator.md`;
  commit.
- [ ] **Step 2:** Enable `plan`. One dry run, then one small `code` issue. Expected: a plan naming no Cargo file.
- [ ] **Step 3:** Enable `implement` on that issue. Expected: red and green pass in the sandbox, a pull request whose
  CI is green.
- [ ] **Step 4:** One `docs` issue the same way.
- [ ] **Step 5:** Enable `ideate`; one dry run.
