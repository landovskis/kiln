# Spike: CityLoom's Bazel build in a gate sandbox

Ran 2026-12-27 for the design in `2026-12-27-gates-under-bazel-design.md`. CityLoom `main` at `fe3ce8c8`, in a scratch
clone. Docker 29.10.2 on macOS arm64 (8 CPUs, 15.6 GiB, linuxkit 7.0.14, overlay2).

## Verdict

The design can be built. Steps 1, 2, 4 and 5 passed, step 3 **failed as the design has it** and passed with one more
fetch step. 4 CPUs and 8 GB sufficed for everything run here. The changes the design and plan need are in the last
section.

## Setup

- Image: `debian:trixie-slim`, then `apt-get install --no-install-recommends nodejs npm just postgresql-client
  ca-certificates curl git python3 lsof procps build-essential pkg-config libssl-dev`, then
  `bazel-9.4.0-linux-arm64` (sha256 checked against the release's `.sha256`) and a user of uid 2001. 755 MB. No
  Chromium.
- Containers: `--init --cap-drop ALL --cap-add CHOWN --cap-add DAC_OVERRIDE --cap-add FOWNER --cap-add SETUID
  --cap-add SETGID --security-opt no-new-privileges --pids-limit 4096 --memory 8g --cpus 4`, commands run with
  `docker exec --user 2001`. Unlike Kiln's: no `--dns 127.0.0.1` and no proxy (the fetch went straight to the
  network).
- Postgres: an own `postgres:18` on an `--internal` network. "Network closed" below means
  `docker network disconnect` of the outside network, the database network kept.
- Trees: `/work/fetch` (the base) and `/work/repo` (the branch), both clones.

## The change CityLoom needs (input to the plan's Task 2)

Three things were in the plan; a fourth is needed.

1. `"aarch64-unknown-linux-gnu"` in `supported_platform_triples` of the three hubs.
2. The `aarch64-unknown-linux-musl` wasm-bindgen 0.2.130 archive in `MODULE.bazel`, sha256
   `99ffc93ce80081b91632e2b539b782821a8f3439ab0fddc645287462b2f55d3d` (the release's `.sha256sum`), with its
   `register_toolchains` line, and `("aarch64-unknown-linux-musl", "aarch64", "linux")` in `bazel/BUILD.bazel`.
3. `MODULE.bazel.lock` after `just repin`. The three `third_party/*.lock` files did not change.
4. **Also** a `config_setting(name = "aarch64-unknown-linux-gnu", ...)` (`cpu:aarch64`, `os:linux`, `:gnu`) in
   `bazel/triples/BUILD.bazel`. The server hub renders its `select()` keys from there; without it analysis fails with
   `no such target '//bazel/triples:aarch64-unknown-linux-gnu'`.

`CARGO_BAZEL_REPIN=1 bazel mod deps` updated `MODULE.bazel.lock` after change 4. A first run before change 4 exited
and left the tree unchanged; why was not looked into. The repin was done on Linux arm64 only.

## Step 1: no test target is skipped — passed

`bazel test --build_event_json_file=bep.json //crates/... //bazel:all`: 78 of 78 tests pass (65 `rust_test`, 13 rule
tests of `//bazel:all`); `bazel query 'tests(//crates/... + //bazel:all)'` also gives 78. 23 targets are aborted as
`SKIPPED`, all of them `:web` libraries (wasm only). **So a gate cannot fail on any skipped target**, only on a skipped
test target.

## Step 2: fetch, then test offline — passed, with a shared output base

1. Separate fetch tree with Bazel's defaults: **failed**. The output base is named after the workspace's path, so the
   clone has an empty one (`External repository ... not found and fetching repositories is disabled`).
2. The same with `startup --output_base=/home/kiln/ob` in `~/.bazelrc`, so both trees use one: **passed**, 78 of 78
   in 578 s from an empty disk cache.

The layout with the fetch in the clone's own folder was not run, the separate folder having worked. Switching
workspaces restarts the Bazel server (seen as a warning, harmless).

`bazel fetch //... @crates//... @crates_web//... @crates_server//...` is **not enough**: wasm, rustfmt and the
release configuration then fail offline for want of toolchains and of every `crates_web` crate. These analysis-only
runs, with the network open, supplied them (no actions run):

```sh
bazel fetch //... @crates//... @crates_web//... @crates_server//...
bazel build --nobuild --config=rustfmt //...
bazel build --nobuild --platforms=//bazel/triples:wasm //crates/cityloom_editor:web //crates/cityloom_report_pdf:web \
  //crates/cycling/cityloom_cyclemodel:web //crates/transit/cityloom_transitmodel:web
bazel build --nobuild --config=release-wasm //crates/cityloom_editor:bindgen //crates/cityloom_report_pdf:bindgen
# step 3 adds the hubs' own targets
```

Offline, with `common --nofetch` in `~/.bazelrc` (`scripts/ci/bazel.sh` and `just` take no extra option for every
command) and the fetch's lock copied in (`cp /work/fetch/MODULE.bazel.lock .`): tests, wasm type-check, format check
(Bazel and Prettier), browser build, server and model builder all passed.

`npm ci --ignore-scripts` in the root and in `tests/e2e` passed; Debian's Node 20.19 gets `EBADENGINE` warnings from
packages that ask for 22.

## Step 3: an added crate — failed as designed, passed with one more fetch

Added `humansize = "=2.1.3"` by `crate.spec` to `crates` and `crates_web`, used it in `cityloom_standards`, and ran
`CARGO_BAZEL_REPIN=1 bazel mod deps` (24 s; changes `crates.lock`, `crates_web.lock`, `MODULE.bazel.lock`). The fetch
tree was the base plus the branch's `crates.MODULE.bazel` and `third_party/*.lock`.

- With the commands of step 2: fetch exits 0, and the build then fails offline:
  `no such package '@@rules_rust++crate+crates__humansize-2.1.3//'`. The hubs' targets are tagged `manual`, so
  `@crates//...` matches none of them, and `main`'s `BUILD.bazel` files do not use the new crate.
- With the hubs' targets named: **passed**.

```sh
for hub in crates crates_web crates_server; do bazel query "kind(alias, @$hub//:all)" > /work/$hub.labels; done
bazel build --nobuild $(cat /work/crates.labels /work/crates_server.labels)          # 13 s
bazel build --nobuild --platforms=//bazel/triples:wasm $(cat /work/crates_web.labels) # 4 s
```

Offline after that: the new test passes, the wasm type-check and format check pass, and the full `--config=ci` run has
77 of 78: `cityloom_editor`'s `dependency_guard` rejects the test module this experiment appended to a crate root.

What the fetch does to the lock files:

- The fetch from the base plus the branch's files left `third_party/*.lock` and `MODULE.bazel.lock` byte for byte as
  the branch's. **`MODULE.bazel.lock` therefore changes from the base's in every dependency change.**
- With the branch's `crates.MODULE.bazel` but the base's locks (a forgotten repin): fetch **exits 0** and rewrites
  `third_party/crates.lock` and `crates_web.lock`. Only comparing them catches it.
- `CARGO_BAZEL_LOCKFILE_MODE=error` fails even with good cargo locks, because the facts in the base's
  `MODULE.bazel.lock` are stale. It cannot be used.

## Step 4: Bazel's sandbox and Postgres

- `linux-sandbox` is **not available**: `'linux-sandbox' was requested ... no strategy with that identifier was
  registered`. Bazel falls back to `processwrapper-sandbox` by itself, and everything here ran that way, no flag
  needed. That isolates neither network nor filesystem: the container is the only boundary, as under Cargo.
- On a trial container, `linux-sandbox` worked with `--security-opt seccomp=unconfined --security-opt
  systempaths=unconfined`; `seccomp=unconfined` alone was not enough. Recommendation: do not loosen the container for
  it.
- Tests reach Postgres through `DATABASE_URL` (the targets have `env_inherit`), with no flag. Without it
  `//crates/cityloom_store:work_db` fails (exit 3, `DATABASE_URL must be set`).
- The 24 tests of `cityloom_store`, `cityloom_api` and `cityloom_worker` pass under a role like Kiln's per-item one
  (`CREATEDB NOSUPERUSER ... CONNECTION LIMIT 20`, owner of its database), 82 s.

## Step 5: the recorded output

In `factory/cityloom/scripts/testdata/bep/`: for each case `<case>.json` (the build event file, one JSON object a
line, cut to `targetConfigured`, `targetCompleted`, `actionCompleted`, `testResult`, `testSummary`, `buildFinished`)
and `<case>.<target>.test.log`. `file:///home/kiln/ob/...` URIs are as Bazel wrote them: a reader has to map
`testResult`'s `test.log` URI to the file beside. Recorded with `--config=erase --nocache_test_results`, offline.
The test code added for a case was in the scratch clone only.

| Case | Target | Exit | What the events say | Tests named in the log |
|---|---|---|---|---|
| pass | `//crates/transit/cityloom_transitmodel:unit` | 0 | `testSummary` `PASSED` | `schedule::tests::period_windows_and_day_kinds`, `schedule::tests::periods_have_names_and_hourly_rates`, `tests::retention_is_24_calendar_months` |
| fail | same | 3 | `FAILED` | also `spike_fail::this_one_passes` (ok), `spike_fail::this_one_fails` (FAILED) |
| timeout | same, `--test_timeout=5` | 3 | `TIMEOUT` | three `ok` lines, then `-- Test timed out at ... --`; the sleeping test has no line |
| build-error | same | 1 | `targetCompleted` with `failureDetail`, `actionCompleted`; no `testResult` or `testSummary`; no log | — |
| skipped | `//crates/transit/cityloom_transitmodel:all` | **0** | `:windows_only` (`rust_test rule`) and `:web` (`rust_library rule`): `targetCompleted` `aborted`, reason `SKIPPED`; `:unit` `PASSED` | as pass |
| list | `...:unit --test_arg=--list` | 0 | `PASSED` | four `<name>: test` lines, the ignored one among them |
| list-ignored | `... --test_arg=--list --test_arg=--ignored` | 0 | `PASSED` | `spike_ignored::this_one_is_ignored: test` |

A gate's test id is `<label>::<name>`, with `<name>` as the log prints it. The 13 tests of `//bazel:all` are not Rust
tests: their log holds only its header, so they have no names, only a target and its status.

The compile error's text is not in the kept events: `actionCompleted` points at a `stderr` file.

## Step 6: time, memory, disk (4 CPUs, 8 GB)

**Warm image**, from an empty container: about 21 minutes.

| Part | Seconds |
|---|---|
| fetch (`bazel fetch`) | 29 |
| `npm ci`, both | 2 |
| analysis fetches (wasm, rustfmt, release) | 34 |
| tests, `--config=erase` | 699 |
| tests, `--config=ci --config=erase` | 187 |
| wasm type-check `--config=ci` | 91 |
| format check's rustfmt | 5 |
| browser build (`release-wasm`, two `bindgen`) | 122 |
| server and model builder | 2 |
| `docker commit` | 81 |

The hub targets of step 3 (17 s) were not part of this image; the base does not need them.

- Image: **20.4 GB** (output base 6.3 GB, disk cache 7.0 GB, repository cache 2.5 GB). Two kept images are 41 GB.
- The disk cache is at 7.0 of `.bazelrc`'s 10 GB after one warm build.

**Gate jobs** from the committed image (the container starts in 0 to 1 s):

| | Red | Green |
|---|---|---|
| total | 212 s, 257 s (two runs) | 405 s |
| checked fetch | 15 s, 29 s | 27 s |
| clone and `npm ci` | 3 s, 7 s | 9 s |
| the gate's Bazel work | list at base 24 s, 59 s; list at HEAD 72 s, 62 s; run 98 s, 99 s | tests 304 s; wasm 55 s; format 6 s; listing 4 s; version and completeness checks under 1 s |
| writable layer | 10.9 GB | 6.6 GB |
| peak anonymous memory (sampled every 2 s) | 4.6 to 4.8 GB | 3.9 GB |

The change was a new function and its test in `cityloom_standards`. The cgroup's peak reached the 8 GB limit in every
container, which counts page cache; no process was killed for memory (`oom_kill 0`). Red here is list at base
(`--test_arg=--list`, then `--ignored`), list at HEAD, then run at HEAD, all `--config=erase`. Green is
`bazel test --config=ci --config=erase`, `scripts/ci/bazel.sh wasm --config=ci`, `just format-check`,
`scripts/check-version.sh --unchanged`, the listing and `scripts/ci/bazel_complete.py`.

## Not tried

- Browser tests and the changed specs (no Chromium in the image), so green's time and memory leave them out.
- The fetch through Kiln's proxy, and which hosts it contacts. Bazel, its repository rules and `git` will need to be
  told of the proxy; none of that is proved.
- A change low in the tree (`cityloom_shared`, `cityloom_sync`), which recompiles far more than the one measured. A
  full compile took 699 s, far under the 90-minute green timeout.
- Two jobs side by side, and the fetch in the clone's own folder.

## What the design and plan must change

1. **Task 2** also adds the `config_setting` in `bazel/triples/BUILD.bazel`.
2. **Checked fetch, step 6** is several commands: `bazel fetch`, the three `--nobuild` runs of step 2, and the
   `--nobuild` of every hub target from step 3. Without the last, no dependency change builds.
3. **The lock check** compares `third_party/*.lock` only, before and after the fetch. `MODULE.bazel.lock` changes
   legitimately. A stale lock does not make Bazel fail. (Task 12's "lock comparison".)
4. **Both trees use one output base** (`startup --output_base=...` in the sandbox user's bazelrc), in the warm image
   and in every job; the separate fetch folder then works.
5. **The warm build** (Task 11) runs the analysis fetches before closing the network. Its list already covers the
   rest.
6. **Skipped targets** (Task 7, 8): fail on a test target that is skipped or has no summary, not on any skipped
   target; a skip leaves Bazel's exit code 0. `targetConfigured`'s kind (`... _test rule`) or
   `bazel query 'tests(...)'` says which are tests.
7. **`//bazel:all`'s tests have no test names**: the listing comparison must compare test target labels too, or
   removing one goes unnoticed.
8. **The gates always pass `--config=erase`**, as `scripts/ci/bazel.sh` does, or they compile a variant the warm image
   does not hold.
9. **The design's "Bazel's own sandboxing works inside the container"** is `processwrapper-sandbox`. Since it does not
   confine writes, a test can write to the output base and disk cache of its own job; no other job sees them.
10. **Disk** (Task 14's documentation): 20.4 GB a warm image and up to 11 GB a running job.
11. **Sandbox size**: 4 CPUs and 8 GB do, for the changes measured.

## Review corrections

From a read-only review of this spike. Nothing below was re-run.

- **Unproved:** the lock files the design has Kiln re-serialize were never tried; the spike copied the branch's bytes. If
  `cargo-bazel` rewrites or rejects Kiln's formatting, every dependency change fails.
- The test id rule above is wrong for `#[should_panic]`: libtest logs `<name> - should panic` but lists `<name>`. The
  suffix has to be stripped.
- No fixture has an ignored line in a run log, an analysis failure (a missing `deps` label) or a crashing test.
- Each Bazel run overwrites `test.log` at the same path: read or copy the logs before the next run.
- A job's own tests can write its output base, disk cache, bazelrc and clone, so they can affect what runs after them.
  List tests before running them.
- The hub labels handed to `bazel build --nobuild` derive from branch text: `package_alias` needs a strict pattern, and
  the labels go in a `--target_pattern_file`.
- Not backed by a kept log: the counts of step 1, both runs of step 2, the passing run of step 3 and step 4. The warm
  image's 21 minutes is a sum over three scripts, not one clean build.

## Follow-up: rewritten dependency files and the missing fixtures

Run the same day, after the review. Same host and hardening; each case started from an image holding `main` (with the
arm64 change) fetched by the commands of steps 2 and 3, hub labels in a `--target_pattern_file`, and a few crates built.

### The rewritten files

A throwaway script did the design's step 5: `main`'s `crates.MODULE.bazel` with its `crate.spec` statements replaced by
ones generated from the branch's, parsed with `ast` (git specs included, as they are the base's), and every
`third_party/*.lock` read with `tomllib` and serialized anew. It copies no branch byte. It does not enforce the
checker's other rules. Lock format written, which is the one asked about:

```
# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4
<blank line, then for each package>
[[package]]
name = "..."
version = "..."
source = "..."          # where the entry has one
checksum = "..."        # where the entry has one
dependencies = [        # where the entry has any
 "...",
]
```

| Case | Written locks against the branch's | Fetch | Locks after the fetch against the written ones | Offline build of the branch |
|---|---|---|---|---|
| added crate (`humansize` in `crates`, `crates_web`) | same bytes, all three | exit 0 | unchanged, all three | unit test passes, `:web` builds |
| no dependency change | same bytes | exit 0 | unchanged | the same pass |
| git entries kept (`humansize` in `crates`, `crates_server`, both with git dependencies) | same bytes | exit 0 | unchanged, git entries with them | `cityloom_store:unit` passes, `:server` builds |
| forgotten repin (new spec, base's locks) | (the branch's are the base's) | **exit 0** | `crates.lock` and `crates_web.lock` **rewritten**, `humansize` added; parsed values differ | not run |
| other layout (no header, no blank lines, `k="v"`, lists on one line), added crate | different bytes, same values | exit 0 | `crates.lock` and `crates_web.lock` rewritten **back into cargo's layout** (equal to the branch's bytes), parsed values unchanged; `crates_server.lock`, whose hub did not change, left as written | the same pass |

- **Cargo's layout, written from parsed values, was accepted byte for byte.** It reproduced cargo's own bytes.
- The generated specs do not match the branch's module text, and need not: in every case with a repinned branch the
  `MODULE.bazel.lock` the fetch wrote was equal to the branch's.
- **Comparing parsed values is sound for what was tried**: equal when only the layout differed, different on the
  forgotten repin. Comparing bytes is also right as long as Kiln writes cargo's layout.
- Not tried: a lock with a package nothing needs, a version or checksum changed by hand with the specs unchanged, and a
  removed dependency. A git entry that differs from the base's is the checker's to refuse, and was not tried.

**A change the design needs:** step 3 allows a package that is from crates.io with a checksum, or identical to one of
the base's. Each lock also holds its root, `direct-cargo-bazel-deps`, which has neither `source` nor `checksum` and whose
`dependencies` change with every added crate. The checker needs a rule for it, or it refuses every such change.

### The added fixtures

Same folder and conventions; the cut now also keeps any event that has `aborted`. All `--config=erase
--nocache_test_results`, offline. `...transitmodel:unit` is `//crates/transit/cityloom_transitmodel:unit`.

| Case | Target | Exit | What the events say | What the log shows |
|---|---|---|---|---|
| should-panic | `...transitmodel:unit` | 0 | `PASSED` | `test spike_panic::this_one_must_panic - should panic ... ok` |
| should-panic-list | same, `--test_arg=--list` | 0 | `PASSED` | `spike_panic::this_one_must_panic: test`, without the suffix |
| ignored | same | 0 | `PASSED` | `... ignored` and `... ignored, needs the network`; `2 ignored` |
| analysis-failure | the same with a `deps` label that does not exist, and `//crates/streets/cityloom_streetsmodel:unit`, `--keep_going` | **1** | `configuredLabel` of the missing label aborted `ANALYSIS_FAILURE`; the broken target's `targetConfigured` aborted `ANALYSIS_FAILURE`, **with no `targetKind`**, no `targetCompleted`, result or summary; the other target `PASSED` | only the other target's log (`analysis-failure.unit.test.log` is `streetsmodel`'s) |
| abort | `...transitmodel:unit` with `std::process::abort()` in a test | 3 | `testResult` and summary `FAILED` | `running 4 tests` and **nothing more**: no test line, not even of those that passed, and no result line |

For Task 7 and 8: strip ` - should panic` from a run log's name; a broken target cannot be recognised as a test from
its events, so compare against the tests expected (the listing, or `bazel query`); a `FAILED` target may name no test
at all.
