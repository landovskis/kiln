# Gates, sandbox and prompts under Bazel (phase 2)

Status: approved 2026-12-27; amended the same day after the spike (amendments not yet approved). Builds on phase 1 (`2026-12-27-factory-settings-in-kiln-design.md`, PR 63).
Facts about CityLoom are as of its `main` at `fe3ce8c8`.

## Intent

CityLoom is Bazel-only: it has no `Cargo.toml`. Kiln's gates, their sandbox, its import rules, the planner's rules and
the station prompts all assume Cargo, so phase 1 left plan, implement and ideate disabled. Phase 2 ports them so that
Kiln can plan and build CityLoom issues again.

## Goals

- Plan, implement and ideate run against CityLoom's current `main`, for the `code` and `docs` flows.
- No Starlark, build script or other code of a branch runs while a gate or warm-image container has network access.
- A test that a branch removes, ignores or stops building is still caught.
- Every path list that protects something matches CityLoom as it is now, and a test fails when one goes stale.

## Non-goals

- The `tests` flow. Its proof uses cargo-mutants, which needs a Cargo manifest. Such issues go to a person until a
  later design.
- A Cargo repository. Kiln serves only CityLoom.
- A shared remote build cache.
- Changing merge, deploy or intake beyond what is named here.

## Anti-goals

- A gate that passes because it ran fewer tests than the branch has.
- A branch that can change what a later job builds from.
- The product owner accepting, in the user's place, a change to accounts, sharing, sync, stored data or deployment.

## Constraints found

- Bazel runs repository rules and module extensions during fetch, and they can run programs. CityLoom's own
  `bazel/design_system.bzl` writes a shell script that way. `cargo fetch` ran nothing.
- CityLoom does not build on Linux arm64, which this host's Docker is. The three crate hubs leave
  `aarch64-unknown-linux-gnu` out of `supported_platform_triples`, so Bazel would **skip** targets there, not fail them.
  wasm-bindgen is registered for macOS arm64 and Linux x86_64 only; its release publishes a Linux arm64 program.
- `bazel/design_system.bzl`, run during fetch, reads `third_party/crates.lock` line by line and puts what it finds into a
  shell script. A lock file is therefore input to a shell, and it is not read as TOML.
- `.bazelrc` imports `user.bazelrc` from the workspace if it is there.
- Bazel targets run no doctests; `cargo test` did.
- The Cargo crates are gone or split: `cityloom_server` is now `cityloom_api`, `cityloom_store` and `cityloom_worker`;
  the editor's slices are crates of their own; `contrast.rs` is in `cityloom_shared`. `GUARDED` and `accept.py` still
  name the old paths.
- Today `accept.py` would let the product owner accept a change to `crates/cityloom_account/`: its `RISKY` list names the
  account code where it used to be.
- Kiln has no unit tests of `gate.py`, `accept.py` or `faults.py`; their tests stayed in the repository they came from.

## Approaches: how the gates get dependencies

1. **Checked fetch (chosen).** Fetch with `main`'s build rules. The branch contributes only data: declared crate
   versions and lock files, checked first. Dependency changes keep working. Cost: a checker, and a mistake in it reopens
   the hole.
2. **`main` only.** Never fetch from a branch. Simplest and safest; every issue that changes a crate goes to a person.
3. **Branch fetch behind the proxy allowlist.** Least work; branch code would run with network access to hosts that
   include GitHub, and could alter what the gate then builds.

## Design

### Where the gate code lives

`gate.py`, `accept.py`, the helpers of `faults.py` that `gate.py` still uses, `capture-app.sh` and whatever else Kiln
runs from `scripts/factory/` move to `factory/cityloom/scripts/`, and stay in Python. `scripts/factory/` is deleted.
The sandbox mounts `factory_dir` read-only at `/opt/kiln/factory`. The scripts no longer find the served checkout from
their own path: they are told it, and still import `scripts/ci/ci_changes.py` and `spec-map.json` from the main checkout,
never from the branch. No path in Kiln names `.claude/factory/`.

### The toolchain image and the warm image

The Dockerfile drops rustup, cargo, wasm-bindgen-cli and cargo-mutants. It adds Bazel, at the version of CityLoom's
`.bazelversion`, checked against a pinned sha256. It keeps the C toolchain, `just`, Node, Chromium and Claude Code.

On top of it, Kiln builds a **warm image** from a commit of `main`. In a container with the registries open it fetches
that commit's dependencies and nothing is compiled. The network is then closed, so that no build script or macro of any
crate runs with it, and each configuration the gates use is compiled (tests, tests with `--config=ci`, the wasm
type-check, the format check, the browser build). The container is committed with its repository cache, disk cache and
output base. The analysis fetches of the checked fetch's step 6 run before the network closes. The fetch tree and the
branch share one output base, set in the sandbox user's bazelrc. Every gate and station sandbox starts from such an image, and Docker's copy-on-write gives each its own
copy, so no branch can change what another job reads.

An image is keyed by a hash of what decides dependencies and toolchains: `.bazelversion`, `.bazelrc`, `MODULE.bazel`,
`bazel/`, `third_party/`, the `package-lock.json` files and Kiln's Dockerfile. A job takes the image of **its base
commit's** key, and Kiln builds it first when there is none. So a branch behind `main` never needs a host that gate jobs
lack. Kiln keeps the two last used. A change to other files needs no new image: Bazel compiles what changed.

Hosts that only the image build needs (the Bazel Central Registry, Bazel's and Rust's release hosts, GitHub's release
assets) are allowed to it alone. Gate jobs keep the registries they have.

### The checked fetch

For each job, before the network is closed:

1. Make the **fetch tree**: the tree of the job's base commit, which is on `main`.
2. Read the branch's `third_party/crates.MODULE.bazel` with Python's `ast`. With every `crate.spec(...)` statement taken
   out, it must equal the base's. A spec the branch adds or changes takes only literal arguments: `package`, `version`
   (exact, `=x.y.z`), `features`, `default_features`, `repositories` (hubs the base has), `package_alias`. No `git`,
   `path` or registry argument. `package` and `package_alias` match strict name patterns, since labels made from them reach
   a command line. A carriage return anywhere in the file is refused.
3. Read the branch's `third_party/*.lock` as TOML, with only the keys cargo writes. A package is either from the
   crates.io registry with a checksum, or identical to an entry the base has (the git dependencies). Each name, version,
   feature, checksum and dependency must match a strict pattern. The one exception to the first rule is the lock's root,
   `direct-cargo-bazel-deps`: one entry with the base's name and version, no source or checksum, and dependencies that
   name packages of the same lock. No crates.io package may have the name of a crate that any base lock or spec takes
   from git, or that the module file annotates: `main`'s patch scripts run on a crate chosen by name.
4. Refuse if the branch changes `MODULE.bazel`, `bazel/**` (except `slices.bzl`, below), `.bazelrc`, `.bazelversion`,
   `.bazelignore`, `REPO.bazel`, `third_party/BUILD.bazel`, `tools/**`, adds a `.bzl` or `.scl` file anywhere, or tracks a
   `user.bazelrc`. The message says that a person has to make this change.
5. **Write** the dependency files into the fetch tree from the parsed values: the base's `crates.MODULE.bazel` with its
   specs replaced by generated ones, and lock files serialized anew in cargo's own layout. No byte of the branch is copied. Python and Starlark
   do not lex alike, and a rule of `main`'s may read a lock as text; both then see only what Kiln wrote.
6. There, as the restricted user, first resolve without fetching any crate (`bazel mod deps`) and compare the locks as
   below, so that a lock resolved anew never reaches a crate's patch script unchecked; then `bazel fetch //... @crates//... @crates_web//... @crates_server//...`; then
   `bazel build --nobuild`, which analyses without running actions, for the rustfmt, wasm and release configurations;
   then the same over every target of the three crate hubs, the labels checked against a pattern and passed in a
   `--target_pattern_file` (without it an added crate is never fetched). A forgotten repin does not fail: Bazel rewrites
   the lock and exits 0. So if the parsed values of any `third_party/*.lock` differ from what Kiln wrote, the job fails
   and says to run `just repin`.

The branch's `MODULE.bazel.lock` is not used: it records extension results that Bazel would trust. The run uses the one
the fetch wrote, which differs from the base's after every dependency change.

`npm ci --ignore-scripts` for the two `package-lock.json` files stays as it is today: it runs on the branch's files, with
`.npmrc` removed, and runs no package code.

Then the network is closed, and the gate runs on the branch with Bazel told not to fetch. Anything not fetched fails
there.

The checker is a script in the factory folder, run in the sandbox. It reads the branch's files as data.

### The gates

Every test is named `<label>::<name>`, for example `//crates/cityloom_sync:unit::model::tests::merges`. The gates read
Bazel's build event file for each test target's result and log, not its console output. Exit 1 is a failed build and exit
3 a failed test.

The test targets expected are those `bazel query` names; one that is skipped, not built or without a result fails the
gate, though Bazel exits 0 on a skip. Targets that are not tests may be skipped (the wasm libraries are). Red and green also run `scripts/ci/bazel_complete.py`,
which fails on tests that no Bazel target runs; the branch cannot have changed it, since `scripts/` is guarded. A crate
that would need its first test target goes to a person.

A run log names a `#[should_panic]` test with ` - should panic`, which the listing does not: it is cut. A test binary that
aborts fails its target and names no test. Each run overwrites its logs, so they are read before the next. The listing
compares test target labels as well as names, because the tests of `//bazel:all` have no names. The gates' host test
commands pass `--config=erase` and the wasm type-check does not, each as `scripts/ci/bazel.sh` does, and green lists
before it runs.

Bazel's `linux-sandbox` does not work in the container, so tests run under `processwrapper-sandbox` and the container is
the only boundary. A branch's tests can write their own job's output base, caches and clone, and so affect its later
steps, as they can under Cargo. No other job sees what they write.

| Gate | Under Bazel |
|---|---|
| red | At the base and at HEAD, lists tests with `bazel test --test_arg=--list` (and again with `--ignored`) over `//crates/... //bazel:all`, then runs them at HEAD. The rules of `judge_red` are unchanged. |
| green | The listing against the red commit's; `bazel test --config=ci --config=erase` over the same targets; the wasm type-check with `--config=ci`; `just format-check`; `check-version.sh --unchanged`; the changed specs, each test the red commit lists of them run and not skipped (unless skipped there too), with no load error and no failure exit. Prints the red commit's new tests that passed. |
| docs, verdict | Unchanged. |
| accept-scope | Path lists rewritten (below). |
| resolved | The Cargo.toml test-switch comparison goes. `BUILD.bazel`, `*.bzl`, `.bazelrc`, `.bazelversion`, `MODULE.bazel`, `MODULE.bazel.lock` and `third_party/**` join `RESOLVED_CHECKS`, compared whole. |
| tests, faults | Removed. |

The browser steps already go through Bazel recipes (`just build`, `just server`, `just e2e-fixtures`) and keep doing so.
A test holds the gate's commands to CityLoom's `scripts/ci/bazel.sh`.

The listing is what guards the set of tests: a `BUILD.bazel` edit that drops, filters out or ignores a test changes it,
and the gate fails.

### The `tests` flow

Triage no longer chooses it: an issue that asks only for tests is labelled for review, with a comment saying why.
Implement and plan refuse a `tests` issue that is already marked. Kiln's Rust code for the flow stays, unreached.

### Import rules

`GUARDED` (in `gate.py` and `import_check.rs`) becomes: the test files as now; `.github/**`, `scripts/**`, `.claude/**`,
`.kiln/**` (Kiln runs its hooks on the host);
`bazel/**`, `.bazelrc`, `.bazelversion`, `.bazelignore`, `REPO.bazel`, `user.bazelrc`, `MODULE.bazel`,
`third_party/BUILD.bazel`, `tools/**`, `justfile`, `tests/e2e/playwright.config.ts`;
`crates/cityloom_editor/src/*_guard.rs`, `crates/cityloom_editor/src/guard_sources.rs` and
`crates/cityloom_shared/src/shared/contrast.rs`.

**The red commit** may, besides stubs, add only:

- lines of `"//crates/...",` to a dependency list of a `BUILD.bazel`;
- entries to `DEPENDS` in `bazel/slices.bzl`;
- entries to the tables of `dependency_guard.rs` and `i18n_guard.rs`, `features.json`, and `.ftl` messages, as now.

It may not add a third-party crate or a new crate.

**The implementer** may change `third_party/crates.MODULE.bazel`, the lock files, `MODULE.bazel.lock` and dependency
lists of `BUILD.bazel` files only when the plan's `## Dependencies` names the file (a lock follows
`crates.MODULE.bazel`). In a `BUILD.bazel`, every changed line is one string entry of a list. The version line is
`version.bzl`'s and stays the batch's.

**As built:** the import rules allow that, but no station is told to make such a change: a change to a third-party crate
goes to a person (below).

### `accept.py`

- `RISKY`: `crates/cityloom_api/**`, `cityloom_worker/**`, `cityloom_account/**`, `cityloom_share/**` and
  `cityloom_sync/**` (accounts, sharing, sync); `cityloom_store/**`, any `store.rs` or `store/`, and the project slice's
  migrations (stored data); `crates/streets/cityloom_streetmodel_builder/**` and every crate of the repository it
  depends on, today `cityloom_streetsmodel` (their code runs in the deploy job).
- `PROTECTED`: the guards at their new paths, and every `BUILD.bazel` and `.bzl` file.
- `VERSION_FILES` is `version.bzl`.

The builder checks each entry against `main`. A test, run when `CITYLOOM_ROOT` is set, fails when a literal path or a
pattern of `GUARDED`, `PROTECTED`, `RISKY` or the red additions matches no file there.

### Planner rules and prompts

- `PLANNER_RED_RULES`: stubs only, as now; a test uses only what its crate already depends on; the red commit may add
  in-repository dependency lines and slice entries; a plan never names `third_party/crates.MODULE.bazel`: the planner
  asks a person when a change needs a third-party crate change, a new crate, a git dependency or a change to the build's
  rules. How to automate crate changes is undecided.
- `factory/cityloom/agents/`: every Cargo command and path in `planner.md`, `test-writer.md`, `implement.md`,
  `resolve.md`, `reviewer.md`, `merge.md`, `writer.md`, `product-owner.md`, `evidence-check.md` and `triage.md` becomes
  its Bazel equivalent; the `tests` flow and `## Faults` go; `.claude/factory/` is named nowhere.

### Stations, evidence and the app step

- Writing stations may run `Bash(bazel *)` in place of `Bash(cargo *)`; the prompt's examples follow.
- They start from the warm image with the same checked fetch. The implementer keeps the crate hosts, and only Bazel is
  told of the proxy. `just repin` cannot run there: it also needs GitHub, for the workspace's git dependency. Crate
  changes go to a person, and how to automate them is undecided.
- Evidence of a test is `bazel test <label> --test_arg=<name> --test_arg=--exact`, with that test's log.
- `capture-app.sh` builds with the recipes the gate uses.
- `provision.sh` checks for `MODULE.bazel`, the right Bazel, `just`, Node and the pinned browser, and nothing of Cargo.

### A change CityLoom needs first

A pull request there for Linux arm64: `aarch64-unknown-linux-gnu` in the three hubs' `supported_platform_triples`
(with the repin that follows), a `config_setting` for that triple in `bazel/triples/BUILD.bazel`, and a wasm-bindgen
archive and toolchain in `MODULE.bazel` and `bazel/BUILD.bazel`.

## What the spike showed

`2026-12-27-gates-under-bazel-spike.md` has the commands and figures. Fetch and offline tests work, an added crate builds
once every hub target is analysed in the fetch, locks written in cargo's layout are accepted byte for byte, tests reach
Postgres, and 4 CPUs with 8 GB suffice. A warm image takes about 20 minutes and 20 GB, a running job up to 11 GB more.

Not tried: the fetch through Kiln's proxy and the hosts it needs, the browser tests, a change low in the crate tree, two
jobs side by side, and a lock with an unneeded package, a hand-edited version or checksum, or a removed dependency.

## Order of work

1. The spike.
2. The CityLoom pull request.
3. Tests for the gate scripts as they are, then the move to the factory folder.
4. Image, warm image, provisioning, checked fetch.
5. Gates.
6. Import rules and `accept.py`.
7. Prompts, station tools, evidence.
8. Enable plan, then implement, then ideate, each proved on one small issue.

## Testing

Test-first. The checker has a test for each way past it that we can name: a changed rule, an added statement, a
non-literal argument, a `git` spec, another registry, a changed git entry, a new `.bzl` file, `tools/bazel`, a
`user.bazelrc`, code hidden behind a carriage return, a fake package inside a TOML string of a lock. Gates are
tested with recorded build event files and logs. The live checks are the spike's list, repeated through Kiln, and one
dry run of each enabled loop.

## Left to the builder

Names, the build event parsing, how Kiln makes and tags the warm image, and how the factory scripts learn the main
checkout.

## My calls, to check

- A new crate goes to a person. The red rules allowed one under Cargo; under Bazel it also takes entries in several
  lists of `slices.bzl` and `BUILD.bazel` files.
- Git dependencies and build rules change only through a person.
- The warm image instead of a mounted cache, one for each dependency key, built from a job's base commit.
- A change to the street model waits for you, not the product owner: its code runs in the deploy job.
- `npm ci` keeps using the branch's lock files, as today.
- `justfile` becomes guarded.
- The `tests` flow's Python is removed rather than kept unused.
- Doctests are no longer run; CityLoom's Bazel build does not run them either.
