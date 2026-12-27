# Gates, sandbox and prompts under Bazel (phase 2)

Status: draft, awaiting approval. Builds on phase 1 (`2026-12-27-factory-settings-in-kiln-design.md`, PR 63).
Facts about CityLoom are as of its `main` at `fe3ce8c8`.

## Intent

CityLoom is Bazel-only: it has no `Cargo.toml`. Kiln's gates, their sandbox, its import rules, the planner's rules and
the station prompts all assume Cargo, so phase 1 left plan, implement and ideate disabled. Phase 2 ports them so that
Kiln can plan and build CityLoom issues again.

## Goals

- Plan, implement and ideate run against CityLoom's current `main`, for the `code` and `docs` flows.
- No Starlark, build script or other code of a branch runs while a gate sandbox has network access.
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
- CityLoom registers wasm-bindgen 0.2.130 for macOS arm64 and Linux x86_64 only (`MODULE.bazel`, `bazel/BUILD.bazel`).
  This host's Docker is Linux arm64, so a sandbox here cannot build the site as it is. The release publishes a Linux
  arm64 program.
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

### The toolchain image

The Dockerfile drops rustup, cargo, wasm-bindgen-cli and cargo-mutants. It adds Bazel, at the version of CityLoom's
`.bazelversion`, checked against a pinned sha256. It keeps the C toolchain, `just`, Node, Chromium and Claude Code.

On top of it, Kiln builds a **warm image** from `main` alone: in a container with the registries open, it fetches
`main`'s dependencies and compiles `main` in each configuration the gates use (tests, tests with `--config=ci`, the wasm
type-check, the format check, the browser build), then commits the container. Its repository cache, disk cache and output
base are inside. Every gate and station sandbox starts from it. Docker's copy-on-write gives each its own copy, so no
branch can change what another job reads.

Kiln rebuilds the warm image before a job when `main`'s `.bazelversion`, `.bazelrc`, `MODULE.bazel`, `bazel/` or
`third_party/` differ from those it was built from, and keeps the previous one only. A change to other files needs no
rebuild: Bazel compiles what changed.

Hosts that only the image build needs (the Bazel Central Registry, Bazel's and Rust's release hosts, GitHub's release
assets) are allowed to it alone. Gate jobs keep the registries they have.

### The checked fetch

For each job, before the network is closed:

1. Make the **fetch tree**: the tree of the job's base commit, which is on `main`.
2. Read the branch's `third_party/crates.MODULE.bazel` with Python's `ast`. With every `crate.spec(...)` statement taken
   out, it must equal the base's. A spec the branch adds or changes takes only literal arguments: `package`, `version`
   (exact, `=x.y.z`), `features`, `default_features`, `repositories` (hubs the base has), `package_alias`. No `git`,
   `path` or registry argument.
3. Read the branch's `third_party/*.lock` as TOML. A package is either from the crates.io registry with a checksum, or
   identical to an entry the base has (the git dependencies).
4. Refuse if the branch changes `MODULE.bazel`, `bazel/**` (except `slices.bzl`, below), `.bazelrc`, `.bazelversion`,
   `third_party/BUILD.bazel`, `tools/**` or adds a `.bzl` file anywhere. The message says that a person has to make this
   change.
5. Put the two kinds of data into the fetch tree and run `bazel fetch //... @crates//... @crates_web//...
   @crates_server//...` there, as the restricted user.

The branch's `MODULE.bazel.lock` is not used: it records extension results that Bazel would trust. The run uses the one
the fetch wrote.

Then the network is closed, and the gate runs on the branch with Bazel told not to fetch. Anything not fetched fails
there. A rule Kiln does not know is refused, never passed through.

The checker is a script in the factory folder, run in the sandbox. It reads the branch's files as data.

### The gates

Every test is named `<label>::<name>`, for example `//crates/cityloom_sync:unit::model::tests::merges`. The gates read
Bazel's build event file for each test target's result and log, not its console output. Exit 1 is a failed build and exit
3 a failed test.

| Gate | Under Bazel |
|---|---|
| red | At the base and at HEAD, lists tests with `bazel test --test_arg=--list` (and again with `--ignored`) over `//crates/... //bazel:all`, then runs them at HEAD. The rules of `judge_red` are unchanged. |
| green | `bazel test --config=ci --config=erase` over the same targets; the wasm type-check with `--config=ci`; `just format-check`; `check-version.sh --unchanged`; the listing against the red commit's; the changed specs. |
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

`GUARDED` (in `gate.py` and `import_check.rs`) becomes: the test files as now; `.github/**`, `scripts/**`, `.claude/**`;
`bazel/**`, `.bazelrc`, `.bazelversion`, `MODULE.bazel`, `third_party/BUILD.bazel`, `tools/**`, `justfile`;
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

### `accept.py`

- `RISKY`: `crates/cityloom_api/**`, `cityloom_worker/**`, `cityloom_account/**`, `cityloom_share/**` and
  `cityloom_sync/**` (accounts, sharing, sync); `cityloom_store/**`, any `store.rs` or `store/`, and the project slice's
  migrations (stored data); `crates/streets/cityloom_streetmodel_builder/**` (deployment).
- `PROTECTED`: the guards at their new paths, and every `BUILD.bazel` and `.bzl` file.
- `VERSION_FILES` is `version.bzl`.

The builder checks each entry against `main`. A test, run when `CITYLOOM_ROOT` is set, fails when a literal path or a
pattern of `GUARDED`, `PROTECTED`, `RISKY` or the red additions matches no file there.

### Planner rules and prompts

- `PLANNER_RED_RULES`: stubs only, as now; a test uses only what its crate already depends on; the red commit may add
  in-repository dependency lines and slice entries; a dependency change needs `## Dependencies` naming
  `third_party/crates.MODULE.bazel` and each `BUILD.bazel`; the planner asks a person when a change needs a new crate,
  a git dependency or a change to the build's rules.
- `factory/cityloom/agents/`: every Cargo command and path in `planner.md`, `test-writer.md`, `implement.md`,
  `resolve.md`, `reviewer.md`, `merge.md`, `writer.md`, `product-owner.md`, `evidence-check.md` and `triage.md` becomes
  its Bazel equivalent; the `tests` flow and `## Faults` go; `.claude/factory/` is named nowhere.

### Stations, evidence and the app step

- Writing stations may run `Bash(bazel *)` in place of `Bash(cargo *)`; the prompt's examples follow.
- They start from the warm image with the same checked fetch. The implementer keeps the crate hosts, so that
  `just repin` works; only Bazel is told of the proxy, as only Cargo is now.
- Evidence of a test is `bazel test <label> --test_arg=<name> --test_arg=--exact`, with that test's log.
- `capture-app.sh` builds with the recipes the gate uses.
- `provision.sh` checks for `MODULE.bazel`, the right Bazel, `just`, Node and the pinned browser, and nothing of Cargo.

### A change CityLoom needs first

A Linux arm64 wasm-bindgen archive and toolchain in `MODULE.bazel` and `bazel/BUILD.bazel`, as a pull request there.

## Unverified, so proved first

None of the Bazel mechanics above has been run in a sandbox. Before any port, a throwaway spike on this host must show:

1. After the fetch, `crate_universe`'s extension and a full test run work with no network. If the fetch tree cannot be a
   separate folder, the fetch runs in `/work/repo` with the fetch tree checked out, and the branch is checked out after
   the network closes.
2. A crate added by the checked fetch builds offline.
3. Bazel's own sandboxing works inside the container, and tests reach Postgres.
4. Listing and running through the build event file gives the names above.
5. Time, memory and disk for the warm image and for one gate job. The sandbox's defaults (4 CPUs, 8 GB) may need
   raising.

If 1 or 2 cannot be made to work, this design comes back for a decision; the fallback is approach 2.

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
non-literal argument, a `git` spec, another registry, a changed git entry, a new `.bzl` file, `tools/bazel`. Gates are
tested with recorded build event files and logs. The live checks are the spike's list, repeated through Kiln, and one
dry run of each enabled loop.

## Left to the builder

Names, the build event parsing, how Kiln makes and tags the warm image, and how the factory scripts learn the main
checkout.

## My calls, to check

- A new crate goes to a person. The red rules allowed one under Cargo; under Bazel it also takes entries in several
  lists of `slices.bzl` and `BUILD.bazel` files.
- Git dependencies and build rules change only through a person.
- The warm image instead of a mounted cache.
- `justfile` becomes guarded.
- The `tests` flow's Python is removed rather than kept unused.
- Doctests are no longer run; CityLoom's Bazel build does not run them either.
