#!/usr/bin/env python3
"""The software factory's red and green gates (CLM-27).

Every gate takes `--main <main checkout>`, the served repository's: CI's rules (`scripts/ci/`) are read there, never in
the branch (ci.py).

    gate.py red   --main <main> --repo <worktree> --base <rev>   the test-writer's red commit is HEAD
    gate.py green --main <main> --repo <worktree> --base <rev> --red <sha>   the implementer's green head is HEAD
    gate.py docs  --main <main> --repo <worktree> --base <rev>   the writer's documentation head is HEAD
    gate.py accept-scope --main <main> --repo <worktree> --base <rev>   may the product owner accept HEAD
    gate.py verdict --main <main> --repo <worktree> --verdict <file> --folder <scratch>
                                                                 the product owner's verdict of HEAD carries its proof
    gate.py resolved --main <main> --repo <worktree> --base <new base> --old <head before the rebase>
                                                                 a conflict's resolution at HEAD kept both sides
    gate.py faults --main <main> --repo <checkout> --faults <file> [--folder <scratch>]
                                                                 a plan's faults name code that yields faults
    gate.py tests  --main <main> --repo <worktree> --base <rev> --faults <file> [--take-faults] [--proved <sha>] [--brief] [--report <file>]
                                                                 the tests flow's head changes only tests, and they pass

The red gate passes a red commit when its new tests compile and every one of them fails, and every test that was there
before still passes, none newly ignored. A new test that already passes proves nothing and is refused, as is a red commit
with no new test. The tests are those of `BAZEL_TARGETS`, each named `<label>::<name>` and read from Bazel's build event
file and test logs (bazel_results.py): a test target that `bazel query` names and that is skipped or not built fails the
gate, one that is gone since the base does too (some have no test names), and one that fails without naming a test proves
nothing. It lists the tests at the base by checking the base out in the same worktree (one output base, built
incrementally) and at HEAD before it runs any, and comes back to where it started; what Bazel rewrote on either side of
that (a stale MODULE.bazel.lock) is thrown away, and a worktree it cannot leave as it was is refused (green lists another
commit the same way).

The green gate passes a head when every test passes, built as CI builds it (`--config=ci`, warnings denied), the wasm
type-check passes, formatting and the version line is the base's, and nothing the test-writer owns changed since the red
commit: no test file (`is_test_file`), no `#[cfg(test)]` block, and nothing else of the guarded set (`is_guarded`: the
checks and the factory itself). Text alone cannot show a test switched off from outside it, so it also lists the tests at
the red commit and asks that the head have every test target and run every test, none ignored that was not ignored there.
So with the browser tests of the specs the red commit changed: each one listed there runs, none skipped unless the code
says so or it skips there too (only a run shows that, so the specs then run at the red commit as well), Playwright loads
what it is given, and it does not exit in failure without naming a test. It prints the red commit's new tests that passed,
which takes a listing at the base too.

Red and green also run `scripts/ci/bazel_complete.py`, which finds tests that no Bazel target runs. Their `bazel test`
commands pass `--config=erase` and the wasm type-check does not, each as `scripts/ci/bazel.sh` does (`bazel query` knows
no such config). With `--lockfile <file>` that file is MODULE.bazel.lock while Bazel runs, the `just` recipes too, and
the commit's is put back after each run.

The docs gate is the documentation flow's, which has no red commit: it passes a head when every file the branch changes
is documentation (the `docs` rule of scripts/ci/spec-map.json) and none is guarded or the site's configuration,
code or dependencies (`SITE_CONFIGURATION`), each page of the site's docs has its
other language's page (`website/docs/` and fr-CA's), and, when the branch changes website/, the site passes the
Documentation workflow's Prettier check and builds in both languages (a broken link fails the build).

The accept-scope check passes a head the product owner may accept in the user's place: it changes only ordinary files of
a feature's folders, none protected or of a risky kind, and the shared lists only gain entries (accept.py has the paths
and the rules).

The verdict check passes the product owner's verdict (a JSON file) when it has the required shape, its `head` is HEAD,
and each criterion's screenshot and script are files of the judgment's scratch folder (accept.py has the shape and the
rules). It wants the worktree clean, so that what was judged is HEAD, and the scratch folder a directory apart from it:
neither in the worktree nor around it.

The tests gate is the tests flow's, for an issue that asks only for tests of code that already works: there is no red
commit. Rule 1: the branch changes only tests: test files (`is_test_file`), the `#[cfg(test)]` items of other Rust files, and
files only a `#[cfg(test)] mod` declares; no file that decides what a check runs (`TESTS_FLOW_CHECKS`: the guarded
files, `RESOLVED_CHECKS`, every `BUILD.bazel` and `.bzl` file, `MODULE.bazel`, `.bazelrc`, `third_party/`), no
documentation, and no browser test (`tests/e2e/`: the flow cannot prove those yet); `TESTS_FLOW_FILES` is empty, so a file
that is none of those is refused. Rule 2: every Rust test of the base is in the head with the same text, attributes
included; so is every other item of the test code the base has (the helpers of a `#[cfg(test)]` module, split item by item
with `rust_text.item_end`, and the whole of a test file such as `tests.rs` or `tests/support/mod.rs`: `test_code`), as
written and in the module it was in, so that a copy elsewhere does not stand for it; no file of a test folder that is not
Rust (golden files, fixtures) is changed or removed. What may be added, in a file or a module the head adds as in
one that exists (a new file is all added code): new tests, new modules of them, and `use` of one explicit path (no glob,
no `as`, no braces); so nothing a test can leave behind or bring in: no helper function, `const`, `static`, `impl`, `trait`,
macro, `extern` or type in a module, no such item and no `use` in the body of a test, no attribute but `cfg(test)`, what a
test is (`test`, `wasm_bindgen_test`, `tokio::test`, `should_panic`, `ignore`) and the lint ones (`allow`, `warn`, `deny`,
`expect`, `rustfmt::skip`): `macro_use`, `macro_export`, `path`, `derive`, `no_mangle`, `cfg(any())` and the like are
refused, raw (`r#`) or not. A test may call only std's value macros (`assert*`, `debug_assert*`, `vec`, `format`, `panic`,
`matches`, `write`, `writeln`, `print*`, `eprint*`, `unreachable`, `unimplemented`, `todo`; `std::`, `core::` or `alloc::`
paths allowed): `include!` reads a file the gate never does, and any other macro, a product's included, can expand to an
impl; so `include_str!`, `env!`, `concat!`, `dbg!` and the like are refused too (a test that reads a fixture through
`std::fs` is allowed here, and refused by the proof: see below). A file that is not text is judged without reading it: one added to a test folder is an
addition, one there changed or removed, one elsewhere, and a Rust file that is not UTF-8, are refused. In a module that exists (and at the top of a whole test file) only a new test or a new module
may be added, and its name may not occur in the file's code (not its comments or strings): a helper there could shadow
what the old tests call (`use super::*`), and in the code under test only a new module may be added. The cost: a new test
calls the product's code (by `crate::` paths) and std's, and brings no helper of its own; a test that needs one goes to a
person. A `#[cfg(test)]` counts as test code only on an item (`rust_text.test_items(items_only=True)`: here, never on a
statement, expression or field); `resolved` and the faults read it as code of any kind, to the end of its block.

Known residual risks of the tests gate (rules 1 and 2), which no text reading closes: a macro's expansion is judged only by
the whitelist of macros above; new tests run in the same process as the old ones (the environment, the working folder,
statics, files, `std::panic::set_hook`), and the per-test results of rule 3 catch only an old test whose result is missing
or failing; and a new test that reads the product's own source can "catch" every fault without testing any behaviour, which
the proof by faults (`_prove_native`) must account for; a new test's or module's name is looked for only in the file it is added to,
so it may shadow what an old test of a child file takes by a glob (`use super::*`) or what a `macro_rules!` body of another
file names; a test body may also start subprocesses (`std::process::Command`),
use the network, and (`#[sqlx::test(migrations = …, fixtures(…))]`) run SQL from a folder it adds on the shared Postgres.
No symbolic link, submodule or mode change (the executable bit included) is taken anywhere (`_special_modes`).
Rules 3 and 4: the new tests are the listing of HEAD less the base's (`_listing_at`, `_listing`), every test
passes built as the green gate builds it (`--config=ci`), none of the base's is gone or newly ignored, a new one that is
ignored or did not run fails, and `scripts/ci/bazel_complete.py`, `just format-check` and the version line (the base's)
pass; a branch with no new test fails. Rules 1 and 2 are judged from the history alone, so a failure of them runs no
Bazel. The plan's faults (`--faults`) are read first: one that is missing or malformed refuses (exit 2), and with
`--take-faults` their file is deleted there, before anything of the branch runs: a test runs as the user the gate runs as, so what the
gate can read a test can. The faults are made from the files of the branch's worktree, not of main: rule 1 lets no product code
change, so the code they fault is the base's. The proof by
faults (`--proved <sha>` keeps the proof made at that head over a rebase that changed nothing it rests on, on the caller's
word that one was made; `--brief` leaves the faults out of what is printed, and `--report <file>` keeps the whole) is
`_prove_native`'s, and is the only way to pass. Each new test is run alone with `bazel test --config=erase
//crates/<crate>:unit --test_arg=<name> --test_arg=--exact`, then under each fault of the plan (the file applied, put back
after, a note in the git folder while it is applied: a gate that finds one refuses). A catch is a test that ran and failed
on the rebuilt target of its own crate; a skipped or unbuilt target, a selector that ran no test and a fault of another
crate are "not run", a fault that does not build is counted, a test Bazel killed is `hung`. Before the faults, each test runs `REPEATS` times alone (all must
pass: else "not repeatable") and once under a comment added to each faulted file (the control run: a test that fails there reads
the file, and is refused); a catch counts only when the fault fails the test `CATCH_RUNS` times in a row; a faulted run is killed after
`BUILD_TIMEOUT + NATIVE_TIMEOUT` and counted `hung`, and SIGTERM or SIGINT put the file back. A test with no catch fails
(`catches none of the <n> faults run`), and so does a proof in which no fault ran. A new test whose added text reads
files (`std::fs`, `File::`, `include_str!`, `Command::`, `CARGO_MANIFEST_DIR`, `env::var`, `from_path`, `csv::`...), or calls
a function or module of its crate that does (`readers_of`, over every .rs file of the crate at the base, test-only code
included, closed over calls within the crate), has its catches refused. What the proof does not see: a content assertion
through a dependency or a helper on none of those lists can still be credited, and an old test weakened through state it
shares with the new tests (one process) is not seen at all. The owner reviews every tests-flow pull request. Reader rule: calls are
read by syntax (`name(`, `name::`, `::name`, never after a `.`: a method's receiver is unknown, so a method call is never
taken for a reader's), with only `mod tests` left out (a `#[test]` function is an item, and a reader), and `m::f(` is taken as `f` (no path resolution).
Known residual risks of it, which no rule here closes: a reader re-exported under another name (`pub use ... as`), a
reader generated by a macro, one held in a `static` / `LazyLock` are not seen; nor a `const` that `include_str!`s (CityLoom
has one in each of the 22 crates with .ftl files at 53c91000, the type being `Words` in five: `pub const RESOURCES: Resources =
Resources { en: include_str!("i18n/en.ftl"), ... }`, and Fluent faults do run on those files: `assert!(crate::RESOURCES.en.contains(..))` would be credited for a Fluent fault while it
exercises no product code); a reader used as a value through an old `use` (`let f: fn() -> String = sources; f()`), an alias
in the base module's `use` (`use ... as s; s()`), and a method of a type that reads files (`x.read()`: the receiver's type is
unknown, so no method call is refused). `File::` and `Command::`, spelled so, are reads whatever the crate defines or imports
under those two names, and so is a helper that calls what a `use` of its own file renames (`use tokio::process::Command as Cmd;
Cmd::new(..)`). Not seen, and so credited, is a reader that spells neither: a type alias (`type F = File; F::open(..)`), a rename
imported from another file (`pub use tokio::process::Command as Cmd;` there, `use crate::a::Cmd;` here), a module that is not
std's under another name (`use tokio::fs as tfs; tfs::read(..)`), and a crate that reads by functions of its own
(`fs_err::read(..)`; `fs_err::File::open` is seen). `--proved` rests on the caller's word: the gate keeps no record of the proofs
it made. A `Path::new`
(`Path`, `PathBuf`) is a read only where a file of the crate has `use std::...` bringing it in and no file of the crate defines
the name (`std_types_of`, per file for a helper): a same-named definition elsewhere in the crate, a glob or `super::*` import, a
re-export and a `tokio` or other crate's type of that name all hide it. `Path::new` alone reads no content: `metadata`,
`read_dir` and `canonicalize` have patterns of their own. The rule also refuses too much, which is the safe side: a `File::` or
`Command::` inside a string literal, and a type of that name that opens nothing (a protocol's `Command`, renamed or not). The owner reviews every tests-flow pull request.

The faults check is the tests flow's, before its plan is posted (it has no base): every file, function and Fluent message
the plan's `## Faults` (faults.py has the shape) names is there and yields a fault, and the entries are no more than
`LIMITS["native"]`. It lists Rust's faults with cargo-mutants (`MUTANTS_VERSION`) in a stub workspace written in
`--folder` (a new temporary folder when none is given), never in the checkout, and builds nothing. Markup and CSS faults
are not made: the flow cannot prove those kinds, and a plan that names them is refused.

The resolved gate judges the rebase of a PR that conflicted with main, from the history alone: the old base (the merge
base of `--old` and `--base`), the branch's head before the rebase (`--old`, which the caller takes from the PR, not
from whoever resolved), the new base, HEAD and the red commits of both. It passes HEAD when every test is as often there as the two sides
left it (a Rust test function or a Playwright test, by file, name and text, attributes included; new ones may be added);
every guarded file, the `#[cfg(test)]` items of every other Rust file (with the attributes above them) and the whole of
a file declared for tests is the branch's where main left it alone, main's where the branch left it alone or both made it
the same, and otherwise differs from main's by the same lines added and removed as the branch's own change (git's
minimal diff, so a line moved counts), or is what `git merge-file` makes of the two with no conflict, with the mode the
branch's change gives it. A file's inner `cfg` and `cfg_attr` attributes count with its test code. So judged too, for
this gate alone, are what else decides what a check runs (`RESOLVED_CHECKS`). No file changed from main's holds a
conflict marker, and one that is neither side's is an ordinary file of UTF-8 text; and the version line is the new base's. It reads the history as it was made: replace refs
are off, and a grafts file is refused. It runs no test: the flow's own gates follow it.

The red proof is run at an earlier commit than HEAD, and the green gate compares from the last red commit, so each red
commit (one whose message has a `Factory-Red:` line) is held too. The new base to HEAD has no merge commit; it has as
many red commits as the new base to `--old` had (merge commits aside, which a rebase leaves out), and as many at its
start; and, in order, each has the `Factory-Red:` line of the one it was, and holds that one's tests, guarded files,
test code and checks as HEAD is held to hold `--old`'s, judged from where that one left main. Other commits are not
held: no gate runs at one.

The red, green and tests gates need DATABASE_URL (the server's tests); the docs and resolved gates, accept-scope and
verdict do not.
Exit 0 passes, 1 fails with the problems listed, 2 refuses to run (for faults, a plan that is malformed or names a kind
the flow cannot prove, cargo-mutants not at `MUTANTS_VERSION` in the main checkout's `.tools/bin` or on PATH, or a
`cargo mutants --list` that cannot run, times out or gives no JSON; a dirty worktree, a red commit not in the history, no
database, a verdict file that cannot be read as JSON, a
scratch folder that is not a directory, or is in or around the worktree; for resolved, a HEAD not after the new base, an
`--old` already on it, with no commit of its own or with no single merge base with it, a grafts file, or a history git
cannot read; for red, green and tests, a listing Bazel cannot give at the base or the red commit, a Bazel that cannot run, or a
`--lockfile` that is not a file).
Standard library only; test_gate.py tests it, and test_accept.py the shared lists and modes of accept-scope.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from collections import Counter
from contextlib import contextmanager, nullcontext
from dataclasses import dataclass, field
from functools import lru_cache
from itertools import takewhile
from pathlib import Path
from typing import Callable, Dict, Iterator, List, Optional, Tuple

sys.path.insert(0, str(Path(__file__).resolve().parent))

import accept  # noqa: E402
import bazel_results  # noqa: E402
import ci  # noqa: E402
import faults as fl  # noqa: E402
from ci import glob, rule_for  # noqa: E402
from bazel_results import ITSELF, Target, read_events  # noqa: E402
from rust_text import code_mask, item_end, leading_attributes, test_items, without_comments  # noqa: E402

# What CI tests (`scripts/ci/bazel.sh tests`) and type-checks for wasm (`scripts/ci/bazel.sh wasm`): test_gate.py holds
# these to that script.
BAZEL_TARGETS = ("//crates/...", "//bazel:all")
WASM_TARGETS = (
    "//crates/cityloom_editor:web",
    "//crates/cityloom_report_pdf:web",
    "//crates/cycling/cityloom_cyclemodel:web",
    "//crates/transit/cityloom_transitmodel:web",
)
# Finds the tests that no Bazel target runs.
BAZEL_COMPLETE = "scripts/ci/bazel_complete.py"
LOCKFILE = "MODULE.bazel.lock"

# Only the test-writer writes these: the tests, their fixtures, which tier runs a spec and which specs a change runs.
TEST_FILES = (
    "**/tests.rs",
    "*/**/tests/**",  # a tests/ folder below the root; the root's tests/e2e/ is named entry by entry
    "tests/e2e/tests/**",
    "tests/e2e/fixtures/**",
    "tests/e2e/tiers.json",
    "scripts/ci/spec-map.json",
)
# Nor may the implementer change what decides whether a check passes, or the factory that judges it.
GUARDED = TEST_FILES + (
    ".github/**",
    "scripts/**",
    ".claude/**",
    ".kiln/**",  # Kiln runs its hooks on the host, outside the sandbox
    # What Bazel builds with, and the recipes the gates run.
    "bazel/**",
    ".bazelrc",
    ".bazelversion",
    ".bazelignore",
    "REPO.bazel",
    "user.bazelrc",
    "MODULE.bazel",
    "third_party/BUILD.bazel",
    "tools/**",
    "justfile",
    "tests/e2e/playwright.config.ts",  # which tests Playwright finds, and the app server they run against
    # The guards.
    "crates/cityloom_editor/src/*_guard.rs",
    "crates/cityloom_editor/src/guard_sources.rs",
    "crates/cityloom_shared/src/shared/contrast.rs",
)
# The guarded files the red commit may add to, and only add to (Kiln's import rules judge what it adds).
RED_ADDITIONS = (
    "bazel/slices.bzl",  # only new entries of DEPENDS
    "crates/cityloom_editor/src/dependency_guard.rs",
    "crates/cityloom_editor/src/i18n_guard.rs",
    "scripts/ci/features.json",
)

# What else decides what a check runs or lets pass. Only a conflict's resolution is held to these (`resolved`): a branch's
# own change to one is reviewed like any other, but resolving a conflict is no occasion to make one.
RESOLVED_CHECKS = (
    "justfile",
    "package.json",
    "tests/e2e/package.json",
    "sonar-project.properties",
    "crates/*/src/**/*_guard.rs",
    "crates/*/build.rs",
    "dockerfiles/**",
    "**/.cargo/**",
    "**/.prettierignore",
    "**/rust-toolchain*",
    "**/rustfmt.toml",
    "**/.rustfmt.toml",
    "**/BUILD.bazel",
    "**/*.bzl",
    ".bazelrc",
    ".bazelversion",
    "MODULE.bazel",
    "MODULE.bazel.lock",
    "third_party/**",
)

# Besides the test files, what the tests flow may change: nothing. The old list (the feature list, the spec map, the
# tiers, the contrast measures) served browser tests and a Cargo-era check; a new Rust test needs none of them (a test no
# feature's `code` names is on the inventory's own page), and a file that decides what a check runs is never one to
# loosen in a branch that is to change only tests. Each file that would be let through is one more to guard.
TESTS_FLOW_FILES: Tuple[str, ...] = ()
# What decides what a check runs or lets pass, which no tests-only branch may change: the checks and the factory
# (the guarded files that are not tests), what else `resolved` holds, and every Bazel file (a `BUILD.bazel` says which
# tests a target runs and with what data, a `.bzl` file how, `MODULE.bazel`, `.bazelrc` and `third_party/` what they are
# built with).
TESTS_FLOW_CHECKS = tuple(p for p in GUARDED if p not in TEST_FILES) + RESOLVED_CHECKS + (
    "BUILD.bazel",
    "*.bzl",
    "*.bazelrc",
    "**/*.bazelrc",
    # Bazel's files under their other names, wherever a test may add files: a BUILD file in a folder of tests makes a
    # package of it, and the parent's glob then drops what the folder held.
    "BUILD",
    "WORKSPACE",
    "WORKSPACE.bazel",
    "**/BUILD",
    "**/WORKSPACE",
    "**/WORKSPACE.bazel",
    "**/REPO.bazel",
    "**/MODULE.bazel",
)

# The faults check: cargo-mutants, pinned (kiln-runtime's DEFAULT_SETUP installs this version, and must keep matching it)
# and installed once in the main checkout's .tools, or on PATH where the image puts it; and the most entries a plan may name
# (CLM-100's design measured a fault at about 16 s).
def _main_checkout() -> Path:
    """The main checkout of the repository `--main` is in, from any of its worktrees (git's common directory's)."""
    root = ci.root()
    found = subprocess.run(
        ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"], cwd=root, capture_output=True, text=True
    )
    return Path(found.stdout.strip()).parent if found.returncode == 0 and found.stdout.strip() else root


def mutants_binary() -> Path:
    """Where the main checkout keeps cargo-mutants; `Gate._mutants_ready` looks on PATH when it is not there."""
    return _main_checkout() / ".tools" / "bin" / "cargo-mutants"


MUTANTS_VERSION = "27.1.0"
MUTANTS_INSTALL = f"cargo install cargo-mutants --version {MUTANTS_VERSION} --locked --root .tools"
# The four limits of the proof by faults. Measured under Cargo; re-measure on the first live run (a faulted `bazel test`
# may be far slower, and then the deadline leaves faults out and the gate fails closed: see the design's "Measured on first
# use").
LIMITS = {"native": 40}  # faults run, and entries a plan may name; measured under Cargo; re-measure on the first live run
DEADLINE = 30 * 60  # no fault starts later than this after the first; measured under Cargo; re-measure on the first live run
CAUGHT_ENOUGH = 3  # a test that caught this many is not run again; measured under Cargo; re-measure on the first live run
NATIVE_TIMEOUT = 60  # a test under a fault is killed after this many seconds (`--test_timeout`); measured under Cargo; re-measure on the first live run
# Not measured at all: to be re-measured on the first live run.
# The worst case, with N new tests: a run takes at most BUILD_TIMEOUT + NATIVE_TIMEOUT (21 min) and, once killed, SETTLE_TIMEOUT
# (5 min) more: 26 min. The deadline is checked before each solo run, each control file and each fault, never inside one, so
# the proof ends within DEADLINE + max(26 min for a solo run, N x 26 min for a control file (every owning new test runs under
# it), N x CATCH_RUNS x 26 min for a fault (each pending test, each of its runs)). In practice Kiln's gate_tests_timeout_min
# (120 by default) ends it first, and the gate then fails closed: nothing is passed on a proof that did not finish.
BUILD_TIMEOUT = 20 * 60  # what a faulted `bazel test` may take to build, on top of NATIVE_TIMEOUT, before it is killed and counted `hung`
REPEATS = 10  # a new test is run alone this many times, and each must pass: one that does not is "not repeatable"; re-measure on the first live run
CATCH_RUNS = 3  # a catch counts only when the fault fails the test this many runs in a row (the first and the re-runs); re-measure on the first live run
SETTLE_TIMEOUT = 5 * 60  # after a kill, how long to wait for Bazel's server to be idle again before the file is put back; re-measure on the first live run
TIMED_OUT = 124  # the exit code `run` gives a command it killed at its timeout (as coreutils' `timeout` does)

# What the Documentation workflow (.github/workflows/docs.yml) runs, from tests/e2e/ and website/ (the served repository's workflow is the source).
DOCS_PRETTIER = ("npx", "prettier", "--ignore-path", "../../.prettierignore", "--check", "../../website")
DOCS_BUILD = ("npm", "run", "build")
# A page of the site in English, and the same page in Canadian French.
DOCS_EN = "website/docs/"
DOCS_FR = "website/i18n/fr-CA/docusaurus-plugin-content-docs/current/"
# CI counts all of website/ as documentation, but these are the site's configuration, code and dependencies: a change to
# them is a decision for a person, not pages (a new page's place in website/sidebars.ts is pages).
SITE_CONFIGURATION = (
    "website/docusaurus.config.ts",
    "website/package.json",
    "website/package-lock.json",
    "website/tsconfig.json",
    "website/src/**",
)


def _spec_map() -> dict:
    return _read_spec_map(ci.root() / "scripts" / "ci" / "spec-map.json")


@lru_cache(maxsize=1)
def _read_spec_map(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def is_documentation(path: str) -> bool:
    """Documentation as CI counts it: the first rule of the spec map naming the path is its `docs` rule."""
    rule = rule_for(_spec_map(), path)
    return bool(rule and rule.get("docs"))


def other_language(path: str) -> Optional[Tuple[str, str]]:
    """For a page of the site's docs, the same page in the other language and that language's name; else None."""
    if not path.endswith((".md", ".mdx")):
        return None
    if path.startswith(DOCS_EN):
        return DOCS_FR + path[len(DOCS_EN) :], "fr-CA"
    if path.startswith(DOCS_FR):
        return DOCS_EN + path[len(DOCS_FR) :], "English"
    return None


def is_test_file(path: str) -> bool:
    return any(glob(p, path) for p in TEST_FILES)


def is_guarded(path: str) -> bool:
    return any(glob(p, path) for p in GUARDED)


def is_tests_flow_check(path: str) -> bool:
    return any(glob(p, path) for p in TESTS_FLOW_CHECKS)


def without_test_code(src: str) -> str:
    """A Rust file without the items built only for tests (`rust_text.test_items`: `test` or `all(test, …)`, never
    `any(test, …)`, which is product code too)."""
    kept, at = [], 0
    for start, end in test_items(src, items_only=True):
        kept.append(src[at:start])
        at = end
    kept.append(src[at:])
    return "".join(kept)


def _squash(text: str) -> str:
    return re.sub(r"\s+", " ", text).strip()


_MOD = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*([{;])")


@dataclass(frozen=True)
class CodeItem:
    """An item of a file's test code: where it is (the headers of the modules around it, attributes included, squashed),
    its text as written (attributes and comments above it included; of a module, its header alone), what it is
    (`test`: a test function; `mod`: a module or its declaration; `other`) and its attributes."""

    chain: Tuple[str, ...]
    text: str
    kind: str
    attributes: Tuple[str, ...]
    name: str = ""


def _is_test_function(chunk: str) -> bool:
    """Whether a chunk is a test function alone (rule 2 holds those), with no code before it."""
    found = test_functions(chunk)
    if not found:
        return False
    text = found[0][1]
    head = chunk[: chunk.rfind(text)] if text in chunk else chunk
    return chunk.rstrip().endswith(text.rstrip()) and not any(c for c, m in zip(head, code_mask(head)) if m and not c.isspace())


def test_code(src: str, whole: bool) -> List[CodeItem]:
    """The items of a file's test code, each in the module it is in, the bodies of modules split in turn (with
    `rust_text.item_end`; a `;` after a `}` is no item). The test code is the whole file when `whole`, else its
    `#[cfg(test)]` items (`test_items`)."""
    mask = code_mask(src)
    items: List[CodeItem] = []

    def split(a: int, b: int, chain: Tuple[str, ...]) -> None:
        pos = a
        while True:
            while pos < b and (src[pos].isspace() or src[pos] == "\ufeff"):  # a byte order mark is no code
                pos += 1
            if pos >= b:
                return
            end = min(item_end(src, mask, pos), b)
            text = src[pos:end].strip()
            attributes, after = leading_attributes(src, mask, pos, end)
            mod = _MOD.match(src, after)
            if mod and mod.group(2) == "{" and src[end - 1] == "}":
                items.append(CodeItem(chain, src[pos : mod.end()].strip(), "mod", tuple(attributes), mod.group(1)))
                split(mod.end(), end - 1, chain + (_squash(src[pos : mod.end()]),))
            elif mod and mod.group(2) == ";":
                items.append(CodeItem(chain, text, "mod", tuple(attributes), mod.group(1)))
            elif _is_test_function(text):
                named = re.search(r"\bfn\s+(\w+)", text)
                items.append(CodeItem(chain, text, "test", tuple(attributes), named.group(1) if named else ""))
            elif _code_text(text).strip() not in ("", ";"):  # a comment alone, or a `;` after a `}`, is no item
                items.append(CodeItem(chain, text, "other", tuple(attributes)))
            pos = max(end, pos + 1)

    for a, b in [(0, len(src))] if whole else test_items(src, mask, items_only=True):
        split(a, b, ())
    return items


# The attributes that added test code may carry: what a test is (and how it is run), what is allowed to the compiler,
# and `cfg(test)` alone. Any other (`macro_use`, `macro_export`, `path`, `derive`, `no_mangle`, `no_implicit_prelude`,
# `cfg(any())`, `cfg_attr`, a proc-macro's) can reach beyond the item or switch it off.
_PLAIN_ATTRIBUTES = {
    "test", "wasm_bindgen_test", "wasm_bindgen_test::wasm_bindgen_test", "tokio::test", "sqlx::test", "should_panic",
    "ignore", "track_caller", "allow", "warn", "deny", "expect", "rustfmt::skip",
}  # fmt: skip
_ATTRIBUTE = re.compile(r"#\s*!?\s*\[\s*(?:r#)?([\w:]+)")
# What defines something that outlives the code that defines it, or a name that code can come to mean: in the body of an
# added test none of it is allowed, nor an item (`fn`, `struct`, `use`, … local to the body).
_BEYOND = re.compile(
    r"(?<![\w'#])(impl|trait|macro_rules|macro|extern|union|struct|enum|type|use|mod|static|const)(?![\w'])|(?<![\w#])(fn)\s+\w"
)
# A call of a macro (`name!`, `std::name!`, however it is spaced), but for a keyword before a `!` that is a negation.
_MACRO_CALL = re.compile(r"((?:(?:r#)?[A-Za-z_]\w*\s*::\s*)*(?:r#)?[A-Za-z_]\w*)\s*!\s*[(\[{]")
_NEGATED_AFTER = {
    "if", "while", "return", "match", "else", "in", "break", "continue", "let", "as", "move", "loop", "for", "mut", "ref",
    "yield", "await", "unsafe", "async", "where", "impl", "dyn",
}  # fmt: skip
# The macros an added test may call: std's, which only compute a value or panic. Any other (`include!` reads a file the gate
# does not, `env!`, a product's own) can expand to an item, an impl included.
_VALUE_MACROS = {
    "assert", "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq", "debug_assert_ne", "vec", "format", "panic",
    "matches", "write", "writeln", "print", "println", "eprint", "eprintln", "unreachable", "unimplemented", "todo",
}  # fmt: skip
# The one item that may stand in added test code besides a test and a module: `use` of one explicit path.
_PLAIN_USE = re.compile(r"use\s+(?:crate|self|super|std|core|alloc|[A-Za-z_]\w*)(?:\s*::\s*[A-Za-z_]\w*)*\s*;?")


def _code_text(src: str) -> str:
    """The code of `src` alone, the rest blanked: comments and strings say nothing. A raw identifier stays as written."""
    return "".join(c if m else " " for c, m in zip(src, code_mask(src)))


def _code_words(src: str) -> set:
    return set(re.findall(r"\w+", _code_text(src)))


def _attributes_of(text: str) -> List[str]:
    """Every attribute in the code of `text`, wherever it stands (an item's, a statement's, inner ones), as written."""
    code, found = _code_text(text), []
    for start in _ATTRIBUTE.finditer(code):
        depth, at = 0, code.index("[", start.start())
        while at < len(code):
            depth += {"[": 1, "]": -1}.get(code[at], 0)
            at += 1
            if depth == 0:
                break
        found.append(code[start.start() : at])
    return found


def _odd_cfg(attributes: Tuple[str, ...]) -> Optional[str]:
    """The first attribute that is a `cfg` or `cfg_attr` and not plain `#[cfg(test)]`: it can switch the item off."""
    for attribute in attributes:
        code = _code_text(attribute).replace("r#", "")  # a name is the same raw
        found = re.fullmatch(r"#\s*!?\s*\[\s*cfg\s*\((.*)\)\s*\]", code, re.S)
        if found and found.group(1).strip() == "test":
            continue
        if found or re.match(r"#\s*!?\s*\[\s*cfg_attr\b", code):
            return attribute
    return None


def _not_plain(item: CodeItem) -> Optional[str]:
    """Why code added to the tests can reach beyond itself, or None: an attribute that is not `_PLAIN_ATTRIBUTES`
    (a module is judged by its header alone, each of its items by its own), anything in the body of a test that defines
    something (`_BEYOND`), an item that is neither a test, a module nor `use` of an explicit path."""
    for attribute in _attributes_of(item.text):
        attribute = attribute.replace("r#", "")
        named = _ATTRIBUTE.match(attribute).group(1)
        if named == "cfg" and re.fullmatch(r"#\s*!?\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]", attribute):
            continue
        if named not in _PLAIN_ATTRIBUTES:
            return f"carries `{_squash(attribute)[:40]}`, which can reach beyond it: only `#[cfg(test)]` and what a test is may"
    code = _code_text(item.text)
    if item.kind == "test":
        body = re.search(r"\bfn\s+\w+", code)
        found = _BEYOND.search(code, body.end() if body else 0)
        if found:
            return f"defines something (`{found.group(1) or found.group(2)}`), and the body of a new test may not: it could change what an old test calls"
        for call in _MACRO_CALL.finditer(code, body.end() if body else 0):
            parts = [re.sub(r"\s+", "", part) for part in call.group(1).split("::")]
            if len(parts) == 1 and parts[0] in _NEGATED_AFTER:
                continue  # `if !(…)`
            std = len(parts) == 1 or parts[0] in ("std", "core", "alloc")
            if parts[-1] in _VALUE_MACROS and std and not any(part.startswith("r#") for part in parts):
                continue
            called = "::".join(parts)
            return f"calls `{called}!`, and a new test may call only std's value macros ({', '.join(sorted(_VALUE_MACROS))}): another can expand to anything"
    elif item.kind == "other":
        bare = re.sub(r"#\s*!?\s*\[[^\]]*\]", "", code).strip()
        if not _PLAIN_USE.fullmatch(bare):
            return "is not a test, a module or `use` of one explicit path: new tests call the product's code and std's, and bring no helpers"
        if re.split(r"\W+", bare.rstrip("; "))[-1] in _VALUE_MACROS:
            return "names one of std's value macros, which it could point to another: a new test may not"
    return None


def _added_problem(
    path: str, item: CodeItem, base: str, existing: set, whole: bool, new_file: bool, tests: frozenset = frozenset()
) -> Optional[str]:
    """What is wrong with an item the head adds to a file, or None. In a new file (`new_file`) it stands in no module
    that exists; otherwise `existing` holds the chains of the modules of the base (the file's own level when `whole`), and
    `base` is the file's text there and `tests` the (module, name) of its tests (a test of one of those is the old one, changed: said elsewhere)."""
    shown = f"{path}: `{_squash(item.text)[:60]}`"
    odd = _odd_cfg(item.attributes)
    if odd:
        return f"{shown} is added to the test code under `{_squash(odd)}`, which may switch it off"
    if not new_file:
        named = re.search(r"\b" + re.escape(item.name) + r"\b", _code_text(base)) if item.name else None
        if item.kind == "mod" and item.chain in existing | {()}:
            if named:
                return f"{shown} is a module named as the file already names something: it could replace it"
        elif item.chain == () and not whole:
            return f"{shown} is added to the code under test, and only a new module may be"
        elif item.chain in existing and item.kind not in ("test", "mod"):
            return f"{shown} is added to a test module that exists, where only new tests may be: put it in a new module or file"
        elif item.chain in existing and named and (item.chain, item.name) not in tests:
            return f"{shown} is a test named as the file already names something: in a module that exists it could replace a name"
    why = _not_plain(item)
    return f"{shown} {why}" if why else None


def _new_file_problems(path: str, src: str, whole: bool) -> List[str]:
    """The same for a file the head adds: all of it is added code."""
    found = (_added_problem(path, item, "", set(), whole, True) for item in test_code(src, whole))
    return [problem for problem in found if problem]


def _kept_items(path: str, before: str, after: str, whole: bool) -> List[str]:
    """Rule 2 for the test code of a Rust file: each item the base has, in the module it was in, is in the head as it
    was (a copy in another module does not count); what the head adds is judged by `_added_problem`."""
    problems: List[str] = []
    old, new = test_code(before, whole), test_code(after, whole)
    held = Counter((i.chain, i.text) for i in new)
    for item in old:
        if held[(item.chain, item.text)]:
            held[(item.chain, item.text)] -= 1
        elif item.kind == "test":
            problems.append(f"{path}: the existing test {item.name} is changed or gone")
        else:
            problems.append(f"{path}: the existing test helper `{_squash(item.text)[:60]}` is changed or gone")
    had = Counter((i.chain, i.text) for i in old)
    tests = frozenset((i.chain, i.name) for i in old if i.kind == "test")
    # The modules of the base, where only tests may be added: the file's own level is one when it is all test code.
    existing = {i.chain + (_squash(i.text),) for i in old if i.kind == "mod" and i.text.endswith("{")} | ({()} if whole else set())
    for item in new:
        if had[(item.chain, item.text)]:
            had[(item.chain, item.text)] -= 1
            continue
        problem = _added_problem(path, item, before, existing, whole, False, tests)
        if problem:
            problems.append(problem)
    return problems


# ---- Playwright's output --------------------------------------------------------------------------------------------


def _playwright_entries(report: dict) -> Iterator[Tuple[str, dict]]:
    """Every test of a Playwright JSON report, named `<file>::<title path>::<project>`."""

    def walk(suite: dict, titles: List[str]) -> Iterator[Tuple[str, dict]]:
        for spec in suite.get("specs", []):
            for test in spec.get("tests", []):
                name = " > ".join(titles + [spec["title"]])
                yield f"{spec['file']}::{name}::{test.get('projectName', '')}", test
        for child in suite.get("suites", []):
            yield from walk(child, titles + [child["title"]])

    for top in report.get("suites", []):
        yield from walk(top, [])


def playwright_results(report: dict) -> Dict[str, Optional[str]]:
    """Each test of a report with its status (in a listing, which runs nothing, Playwright says `skipped` of them all)."""
    return {name: test.get("status") for name, test in _playwright_entries(report)}


def playwright_declared_skips(report: dict) -> set:
    """The tests the code itself skips (`test.skip`, `test.fixme`), as a listing shows; not those that skip as they run."""
    return {name for name, test in _playwright_entries(report) if test.get("expectedStatus") == "skipped"}


def spec_of(name: str) -> str:
    """The spec file (relative to tests/e2e/tests) of a test named as `playwright_results` names it."""
    return name.split("::", 1)[0]


def playwright_load_errors(report: dict) -> Dict[str, str]:
    """The files a Playwright report could not load (relative to tests/e2e/tests when they are there), each with its error's
    first line. Playwright leaves such a file's tests out of the report and says why in its top-level `errors`."""
    errors: Dict[str, str] = {}
    for error in report.get("errors", []):
        path = (error.get("location") or {}).get("file", "")
        name = path.split("/e2e/tests/", 1)[1] if "/e2e/tests/" in path else (path or "the specs")
        message = (error.get("message") or "").strip()
        errors.setdefault(name, message.splitlines()[0] if message else "")
    return errors


# ---- #[cfg(test)] blocks --------------------------------------------------------------------------------------------

_CFG_TEST = re.compile(r"#\[cfg\((?:test|(?:all|any)\((?:[^\[\]]*[\s(,])?test(?![\w-])[^\[\]]*\))\)\]")


def cfg_test_blocks(src: str) -> List[str]:
    """The text of every item `#[cfg(test)]` (or a cfg holding `test`) guards, from the attribute to its end."""
    mask = code_mask(src)
    blocks = []
    for found in _CFG_TEST.finditer(src):
        if not mask[found.start()]:
            continue
        depth, j = 0, found.end()
        while j < len(src):
            if mask[j]:
                ch = src[j]
                if ch in "{[(":
                    depth += 1
                elif ch in "}])":
                    depth -= 1
                    if depth == 0 and ch == "}":
                        j += 1
                        break
                elif ch == ";" and depth == 0:
                    j += 1
                    break
            j += 1
        blocks.append(src[found.start() : j])
    return blocks


def _above_attributes(src: str, mask: List[bool], start: int) -> int:
    """Where the attributes that stand right above `start` begin, whatever comments and blank lines are between them."""
    while True:
        end = start - 1
        while end >= 0 and (not mask[end] or src[end].isspace()):
            end -= 1
        if end < 0 or src[end] != "]":
            return start
        depth, at = 0, end
        while at >= 0:
            if mask[at]:
                depth += {"]": 1, "[": -1}.get(src[at], 0)
                if depth == 0:
                    break
            at -= 1
        if not src[:at].endswith("#"):  # not an attribute, or an inner one (`#![…]`), which is what holds it's
            return start
        start = at - 1


_INNER_CFG = re.compile(r"#\s*!\s*\[\s*(?:r#)?cfg(?:_attr)?\b")


def items_for_tests(src: str) -> List[str]:
    """What decides a Rust file's tests: each inner `cfg` or `cfg_attr` attribute (`#![…]` can switch off the file or
    module it is in), then the text of each item built only for tests (`rust_text.test_items`), with the attributes above
    its `#[cfg(test)]` too, which can switch the item off. Both are found in the code alone: a `#[cfg(` in a comment or
    a string would otherwise be read to the next `)]`, taking a real attribute with it."""
    mask = code_mask(src)
    code = "".join(c if is_code else " " for c, is_code in zip(src, mask))
    spans = [(_above_attributes(src, mask, start), end) for start, end in test_items(code, mask)]
    inner = [
        src[found.start() : _bracket_end(code, found.start())]
        for found in _INNER_CFG.finditer(code)
        if not any(start <= found.start() < end for start, end in spans)
    ]
    return inner + [src[start:end] for start, end in spans]


def _bracket_end(code: str, start: int) -> int:
    """Where the first `[` at or after `start` is closed, in code with its comments and strings blanked."""
    depth = 0
    for at in range(code.index("[", start), len(code)):
        depth += {"[": 1, "]": -1}.get(code[at], 0)
        if depth == 0:
            return at + 1
    return len(code)


# ---- judging --------------------------------------------------------------------------------------------------------

_PASSED = {"ok", "expected", "flaky"}
_FAILED = {"failed", "unexpected"}


def judge_red(before: set, red: Dict[str, Optional[str]], kind: str) -> Tuple[List[str], List[str]]:
    """The problems of a red run against the tests listed at the base, and the new tests (sorted)."""
    problems, new = [], []
    for name in sorted(red):
        outcome = red[name]
        if name in before:
            if outcome in _FAILED:
                problems.append(f"{kind}: the existing test {name} fails")
        else:
            new.append(name)
            if outcome in _PASSED:
                problems.append(f"{kind}: the new test {name} already passes: it does not prove the change")
            elif outcome not in _FAILED:
                problems.append(f"{kind}: the new test {name} is ignored or skipped")
    for name in sorted(before - set(red)):
        problems.append(f"{kind}: the test {name} is gone")
    return problems, new


def newly_ignored(listed: set, ignored: set, results: Dict[str, str]) -> List[str]:
    """The tests an earlier commit listed that a run ignores and that were not ignored there (`ignored`)."""
    return sorted(name for name, outcome in results.items() if outcome == "ignored" and name in listed and name not in ignored)


def judge_kept(listed: set, ignored: set, results: Dict[str, str]) -> List[str]:
    """The problems of a run against the tests an earlier commit listed (`ignored` of them ignored there): each of them
    still runs, and none is newly ignored."""
    gone = listed - set(results)
    skipped = set(newly_ignored(listed, ignored, results))
    return [f"Rust: the test {name} is {'gone' if name in gone else 'ignored'}" for name in sorted(gone | skipped)]


def _label_of(test: str) -> str:
    return test.split("::", 1)[0]


def _targets_gone(before: set, now: set) -> List[str]:
    """A target can hold tests with no names (those of //bazel:all), so the targets are compared as the names are."""
    return [f"Rust: the test target {label} is gone" for label in sorted(before - now)]


def _unlike_listing(listed: set, results: Dict[str, str], known: set) -> List[str]:
    """The tests a run and the listing of the same commit do not agree on, but those of `known`, judged elsewhere."""
    unrun = [f"Rust: the test {name} is listed but did not run" for name in sorted(listed - set(results) - known)]
    unlisted = [f"Rust: the test {name} ran but was not listed" for name in sorted(set(results) - listed - known)]
    return unrun + unlisted


@contextmanager
def _history_as_made() -> Iterator[None]:
    """Has every git command run inside, those of the scripts the gate runs too, read each object as it was made:
    `git replace` puts another in its place for all who share the repository's refs."""
    saved = os.environ.get("GIT_NO_REPLACE_OBJECTS")
    os.environ["GIT_NO_REPLACE_OBJECTS"] = "1"
    try:
        yield
    finally:
        if saved is None:
            del os.environ["GIT_NO_REPLACE_OBJECTS"]
        else:
            os.environ["GIT_NO_REPLACE_OBJECTS"] = saved


# ---- running --------------------------------------------------------------------------------------------------------

Runner = Callable[..., Tuple[int, str]]


def run(cmd: List[str], cwd: Path, env: Optional[dict] = None, timeout: Optional[float] = None) -> Tuple[int, str]:
    """Runs a command with its stderr in its stdout, so that what says why it failed stays in order. With a `timeout` it runs
    in a group of its own, which is killed whole when the time is up (the exit code is then `TIMED_OUT`) or when the caller is
    stopped (a signal that raises). That kills the Bazel client and what it started in the group, not Bazel's server, which
    runs in a session of its own and may go on building the faulted file: `Gate._settle` waits for it."""
    print("$ " + " ".join(cmd), file=sys.stderr, flush=True)
    try:
        proc = subprocess.Popen(
            cmd, cwd=cwd, env=dict(os.environ, **(env or {})), stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
            start_new_session=timeout is not None,
        )
    except FileNotFoundError:
        return 127, f"{cmd[0]}: command not found"  # as a shell answers, which `Gate._tool` refuses

    def kill() -> None:
        if timeout is not None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

    try:
        out, _ = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        kill()
        out, _ = proc.communicate()
        return TIMED_OUT, out or ""
    except BaseException:
        kill()
        proc.kill()
        raise
    return proc.returncode, out


# ---- what a test is -------------------------------------------------------------------------------------------------

_TEST_ATTR = re.compile(r"#\[(?:[\w:]+::)?test(?:\s*\([^\]]*\))?\]|#\[wasm_bindgen_test\]")


def test_functions(src: str) -> List[Tuple[str, str]]:
    """Each Rust test function, by name, with its text from its first attribute or doc comment to its closing brace."""
    mask, found = code_mask(src), []
    for attr in _TEST_ATTR.finditer(src):
        if not mask[attr.start()]:
            continue
        name = re.compile(r"\bfn\s+(\w+)").search(src, attr.end())
        if not name:
            continue
        start = attr.start()
        while True:
            line_start = src.rfind("\n", 0, start) + 1
            if line_start == 0:
                break
            previous_start = src.rfind("\n", 0, line_start - 1) + 1
            previous = src[previous_start : line_start - 1]
            if not previous.strip().startswith(("#[", "///")):
                break
            start = previous_start + len(previous) - len(previous.lstrip())
        found.append((name.group(1), src[start : item_end(src, mask, attr.start())]))
    return found


def _js_mask(src: str) -> List[bool]:
    """True for each character of JavaScript code, False inside comments and string or template literals."""
    mask, i, n = [True] * len(src), 0, len(src)
    while i < n:
        if src.startswith("//", i):
            end = src.find("\n", i)
            end = n if end < 0 else end
        elif src.startswith("/*", i):
            end = src.find("*/", i + 2)
            end = n if end < 0 else end + 2
        elif src[i] in "'\"`":
            quote, end = src[i], i + 1
            while end < n and src[end] != quote:
                end += 2 if src[end] == "\\" else 1
            end += 1
        else:
            i += 1
            continue
        for k in range(i, min(end, n)):
            mask[k] = False
        i = end
    return mask


_PLAYWRIGHT_TEST = re.compile(r"(?<![\w.$])test(?:\.(?:only|skip|fixme|fail|slow))?\s*\(")


def playwright_tests(src: str) -> List[Tuple[str, str]]:
    """Each Playwright test of a spec, by title, with its text from `test` to its closing parenthesis. A call with no
    title (`test.skip(condition)` inside a test) is part of its test, not one."""
    mask, found = _js_mask(src), []
    for call in _PLAYWRIGHT_TEST.finditer(src):
        if not mask[call.start()]:
            continue
        first = call.end()
        while first < len(src) and src[first].isspace():
            first += 1
        if first >= len(src) or src[first] not in "'\"`":
            continue
        close = first + 1
        while close < len(src) and src[close] != src[first]:
            close += 2 if src[close] == "\\" else 1
        depth, j = 0, call.end() - 1
        while j < len(src):
            if mask[j]:
                if src[j] in "([{":
                    depth += 1
                elif src[j] in ")]}":
                    depth -= 1
                    if depth == 0:
                        break
            j += 1
        found.append((src[first + 1 : close], src[call.start() : j + 1]))
    return found


# The one line of `version.bzl` that changes with a release. Strict: what it does not match is compared as it stands.
_VERSION_BZL = re.compile(r'(?m)^VERSION = "[0-9]+\.[0-9]+\.[0-9]+"$')


def version_only(path: str, before: str, after: str) -> bool:
    """Whether a version file changed in its one version line alone."""
    if len(_VERSION_BZL.findall(before)) != 1 or len(_VERSION_BZL.findall(after)) != 1:
        return False
    return _VERSION_BZL.sub("", before) == _VERSION_BZL.sub("", after)


class Refused(Exception):
    """The gate cannot judge: say why and change nothing."""


class _Unjudged(Exception):
    """A Bazel run whose tests cannot be judged one by one: what is wrong with it, and the test targets not built."""

    def __init__(self, problems: List[str], not_built: Tuple[str, ...] = ()):
        super().__init__(problems, not_built)
        self.problems = problems
        self.not_built = not_built

    def said(self, unbuilt: str) -> List[str]:
        """The gate's problems, `unbuilt` saying what a target that is not built means here."""
        return ([f"{unbuilt}: {', '.join(self.not_built)}"] if self.not_built else []) + self.problems


@dataclass
class Report:
    gate: str
    problems: List[str] = field(default_factory=list)
    new_tests: List[str] = field(default_factory=list)
    pages: List[str] = field(default_factory=list)
    proof: List[str] = field(default_factory=list)  # the faults gate's entries

    def brief(self) -> "Report":
        """The report without the faults (the tests gate's, for the test-writer): the new tests, those that caught
        nothing, the notes on the proof, and the problems."""
        kept = [p for p in self.proof if p.startswith(("caught nothing:", "the faults"))]
        return Report(self.gate, self.problems, self.new_tests, self.pages, kept)

    def text(self) -> str:
        lines = [f"{'PASS' if not self.problems else 'FAIL'} {self.gate} gate"]
        lines += [f"  new test: {t}" for t in self.new_tests]
        lines += [f"  page: {p}" for p in self.pages]
        lines += [f"  {p}" for p in self.proof]
        lines += [f"  problem: {p}" for p in self.problems]
        return "\n".join(lines)


class Gate:
    def __init__(self, repo: Path, runner: Runner = run, lockfile: Optional[Path] = None, clock: Callable[[], float] = time.monotonic):
        self.clock = clock
        self.repo = Path(repo)
        self.run = runner
        self.lockfile = Path(lockfile).resolve() if lockfile else None
        self._keep_note = False
        self._reader_cache: Dict[str, Tuple[set, set]] = {}  # by package: what reads files there
        self._labels: Dict[str, set] = {}  # by commit: the test targets `bazel query` names there

    # git, always for real: the gates' own reading of the history must not be faked by what they run.
    def git(self, *args: str) -> str:
        return subprocess.run(["git", *args], cwd=self.repo, check=True, capture_output=True, text=True).stdout.strip()

    def _tool(self, cmd: List[str], cwd: Path, env: Optional[dict] = None) -> Tuple[int, str]:
        """Runs a command; a command or tool not found (exit 127) is the machine's, not the change's: refuse."""
        code, out = self.run(cmd, cwd, env)
        if code == 127 or "with exit code 127" in out:
            raise Refused(
                f"`{' '.join(cmd)}` could not run a tool ({_last_error(out)}): set the worktree up first "
                "(`npm ci` at its root and in tests/e2e/, or `just setup`; `just setup-docs` for the documentation site)"
            )
        return code, out

    def _is_ancestor(self, older: str, newer: str) -> bool:
        return subprocess.run(["git", "merge-base", "--is-ancestor", older, newer], cwd=self.repo).returncode == 0

    def _diff(self, a: str, b: str, form: str) -> List[str]:
        """The fields of `git diff <form>` from a to b, each as it is, whatever the repository's configuration hides."""
        # Both sides of a rename: a file renamed away is a change to the path it had. NUL-separated and not stripped: by
        # lines, git quotes a path that is not ASCII, and no pattern would match it. No setting may leave a path out: a
        # submodule's `ignore`, or `diff.relative` in a folder of the repository.
        cmd = ["git", "diff", form, "-z", "--no-renames", "--ignore-submodules=none", "--no-relative", f"{a}..{b}"]
        out = subprocess.run(cmd, cwd=self.repo, check=True, capture_output=True).stdout
        try:
            return [field.decode("utf-8") for field in out.split(b"\0") if field]
        except UnicodeDecodeError as why:
            raise Refused(f"a changed path is not UTF-8: {why.object!r}")

    def _changed(self, a: str, b: str) -> List[str]:
        return self._diff(a, b, "--name-only")

    def _ready(self, database: bool = True) -> None:
        if database and not os.environ.get("DATABASE_URL"):
            raise Refused("DATABASE_URL is not set: the server's tests need a Postgres (`just db`)")
        # Every untracked file, whatever `status.showUntrackedFiles` says.
        if self.git("status", "--porcelain", "--untracked-files=all"):
            raise Refused("the worktree has uncommitted changes: commit or remove them first")

    @contextmanager
    def _checked_out(self, rev: str) -> Iterator[None]:
        """Has the worktree at `rev` for the block (one output base, built incrementally), then comes back to where
        it started, and refuses if it cannot leave the worktree as it was. Only for a gate that found the worktree clean
        (`_ready`): what has changed a tracked file since is the gate's own runs (Bazel rewrites a stale lock), and
        is thrown away, so that no commit is run with another's files."""
        try:
            start = self.git("rev-parse", "--abbrev-ref", "HEAD")
            start = self.git("rev-parse", "HEAD") if start == "HEAD" else start
            self.git("checkout", "-q", "--force", "--detach", rev)
        except subprocess.CalledProcessError as why:
            raise Refused(f"git cannot check out {rev[:12]}: {why.stderr.strip()}") from None
        try:
            yield
        finally:
            try:
                self.git("checkout", "-q", "--force", start)
            except subprocess.CalledProcessError as why:
                raise Refused(
                    f"the worktree could not be put back at {start}, and may be left at {rev[:12]}: {why.stderr.strip()}"
                ) from None
        left = self.git("status", "--porcelain", "--untracked-files=all")
        if left:
            raise Refused(f"checking out {rev[:12]} left changes in the worktree:\n{left}")

    @contextmanager
    def _locked(self) -> Iterator[None]:
        """Has `--lockfile` as the worktree's MODULE.bazel.lock for the block, then puts the commit's back."""
        if self.lockfile is None:
            yield
            return
        here = self.repo / LOCKFILE
        try:
            try:
                here.unlink(missing_ok=True)  # never written through a link a branch committed
                shutil.copyfile(self.lockfile, here)
            except OSError as why:
                raise Refused(f"the lock file cannot be put in the worktree: {why}") from None
            yield
        finally:
            try:
                here.unlink(missing_ok=True)
                if self.git("ls-tree", "--name-only", "HEAD", "--", LOCKFILE):
                    self.git("checkout", "-q", "HEAD", "--", LOCKFILE)
            except (OSError, subprocess.CalledProcessError) as why:
                raise Refused(f"the commit's {LOCKFILE} could not be put back: {why}") from None

    def _bazel(self, *args: str, timeout: Optional[float] = None) -> Tuple[int, str]:
        with self._locked():
            code, out = self.run(["bazel", *args], self.repo, **({"timeout": timeout} if timeout else {}))
        if code in (2, 127):  # not found, or a command line Bazel cannot read: the machine's or the gate's, not the change's
            raise Refused(f"`bazel {args[0]}` could not run (exit {code}): {_bazel_error(out)}")
        return code, out

    def _test_labels(self) -> set:
        """The test targets of the commit checked out, asked for before any of its tests has run."""
        commit = self.git("rev-parse", "HEAD")
        if commit not in self._labels:
            with tempfile.TemporaryDirectory() as tmp:
                out_file = Path(tmp) / "labels"  # not stdout, which a BUILD file's print() would share
                code, out = self._bazel("query", f"--output_file={out_file}", f"tests({' + '.join(BAZEL_TARGETS)})")
                if code != 0:
                    raise _Unjudged([f"Rust: `bazel query` fails: {_bazel_error(out)}"])
                self._labels[commit] = set(out_file.read_text(encoding="utf-8").split())
        return self._labels[commit]

    def _bazel_tests(self, *flags: str) -> Dict[str, Target]:
        """Runs `bazel test` over `BAZEL_TARGETS` and gives each test target as the run left it, built and tested. Read its
        logs before the next Bazel run, which writes over them."""
        expected = self._test_labels()
        with tempfile.TemporaryDirectory() as tmp:
            events = Path(tmp) / "events.json"
            code, out = self._bazel(
                "test", "--keep_going", "--config=erase", "--nocache_test_results", f"--build_event_json_file={events}",
                *flags, *BAZEL_TARGETS,
            )
            if code not in (0, 1, 3):  # 1: something does not build; 3: a test fails
                raise Refused(f"`bazel test` could not run (exit {code}): {_bazel_error(out)}")
            try:
                targets = read_events(events, expected)
            except ValueError as why:
                raise _Unjudged([f"Rust: {why}", f"Rust: `bazel test` exits {code}: {_bazel_error(out)}"]) from None
        unbuilt = tuple(label for label, target in targets.items() if target.status == "not_built")
        skipped = [
            f"Rust: the test target {label} is skipped: its tests did not run"
            for label, target in targets.items()
            if target.status == "skipped"
        ]
        if unbuilt or skipped:
            raise _Unjudged(skipped, unbuilt)
        if code and all(target.status == "passed" for target in targets.values()):
            raise _Unjudged([f"Rust: `bazel test` exits {code} with no test target at fault: {_bazel_error(out)}"])
        return targets

    def _listing(self, *flags: str) -> Tuple[set, set, set]:
        """The test targets of the commit checked out, the tests they name, and those of them that are ignored."""
        found = []
        for which in ((), ("--test_arg=--ignored",)):
            targets = self._bazel_tests(*flags, "--test_arg=--list", *which)
            failed = [f"Rust: {label} fails in the listing" for label, target in targets.items() if target.status == "failed"]
            if failed:
                raise _Unjudged(failed)
            try:
                found.append(set().union(*(bazel_results.listed(target) for target in targets.values())))
            except ValueError as why:
                raise _Unjudged([f"Rust: {why}"]) from None
        if not found[0]:
            raise _Unjudged(["Rust: Bazel lists the tests, and it names none"])
        return set(targets), found[0], found[1]

    def _listing_at(self, rev: str) -> Tuple[set, set, set]:
        """As `_listing`, of an earlier commit: a listing that cannot be had is refused, since nothing would be missed
        against an empty one."""
        with self._checked_out(rev):
            try:
                return self._listing()
            except _Unjudged as why:
                raise Refused(f"Bazel cannot list the tests at {rev[:12]}: {'; '.join(why.said('not built'))}") from None

    def _run_tests(self, *flags: str) -> Dict[str, str]:
        targets = self._bazel_tests(*flags)
        results: Dict[str, str] = {}
        try:
            for target in targets.values():
                results.update(bazel_results.results(target))
        except ValueError as why:
            raise _Unjudged([f"Rust: {why}"]) from None
        return results

    def _completeness(self) -> List[str]:
        """What `BAZEL_COMPLETE` finds wrong. It reads files alone, and runs before any test can have written one."""
        code, out = self._tool([sys.executable, "-I", "-B", BAZEL_COMPLETE], self.repo)
        if code == 0:
            return []
        return [f"`{BAZEL_COMPLETE}` fails: " + "; ".join(line.strip() for line in out.splitlines() if line.strip())]

    def _red_rust(self, before: Tuple[set, set, set]) -> Tuple[List[str], List[str]]:
        """The problems of the tests at HEAD against the base's listing, and the new tests."""
        labels_before, names_before, ignored_before = before
        labels, names, _ = self._listing()
        results = self._run_tests()
        # A target that failed and does not say in which test is no new test, whatever it printed.
        broken = {_label_of(name) for name in results if name.endswith(f"::{ITSELF}")}
        results = {name: outcome for name, outcome in results.items() if not name.endswith(f"::{ITSELF}")}
        problems = _targets_gone(labels_before, labels)
        problems += [
            f"Rust: {label} fails without naming a test (a timeout, an abort or its own check)" for label in sorted(broken)
        ]
        found, new = judge_red({name for name in names_before if _label_of(name) not in broken}, results, "Rust")
        problems += found
        # judge_red takes an old test that is now ignored for one that does not fail.
        problems += [f"Rust: the test {name} is ignored" for name in newly_ignored(names_before, ignored_before, results)]
        unnamed = {name for name in names if _label_of(name) in broken}
        problems += _unlike_listing(names, results, names_before | unnamed)
        return problems, new

    def _green_rust(self, base: Optional[str], red: str) -> Tuple[List[str], List[str]]:
        """The problems of the tests at HEAD, built as CI builds them, against the red commit's listing, and the red
        commit's new tests that passed: those it lists and `base` does not (None: the red commit changes no Rust)."""
        # The red commit is built as the red gate builds it: its stubs warn.
        labels_red, listed, ignored = self._listing_at(red)
        new = listed - self._listing_at(base)[1] if base else set()
        labels, names, _ = self._listing("--config=ci")
        results = self._run_tests("--config=ci")
        problems = _targets_gone(labels_red, labels)
        problems += [f"Rust: {name} fails" for name, outcome in sorted(results.items()) if outcome == "failed"]
        kept = {name: outcome for name, outcome in results.items() if name in names}
        problems += judge_kept(listed, ignored, kept)
        unnamed = {name for name in results if name.endswith(f"::{ITSELF}")}
        problems += _unlike_listing(names, results, listed | unnamed)
        return problems, sorted(name for name in new if results.get(name) in _PASSED)

    def _playwright(self, files: List[str], listing: bool) -> Dict[str, Optional[str]]:
        return playwright_results(self._playwright_report(files, listing))

    def _playwright_report(self, files: List[str], listing: bool) -> dict:
        return self._playwright_run(files, listing)[1]

    def _playwright_run(self, files: List[str], listing: bool) -> Tuple[int, dict]:
        """Playwright's exit code and report."""
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "report.json"
            args = ["npx", "playwright", "test"] + (["--list"] if listing else files) + ["--reporter=json"]
            env = {"PLAYWRIGHT_JSON_OUTPUT_FILE": str(out), "PLAYWRIGHT_JSON_OUTPUT_NAME": str(out)}
            code, _ = self._tool(args, self.repo / "tests" / "e2e", env)
            if not out.exists():
                raise Refused("Playwright wrote no report: run `just e2e` by hand to see why")
            return code, json.loads(out.read_text(encoding="utf-8"))

    def _playwright_listing_at(self, rev: str) -> dict:
        """The listing of an earlier commit; one that cannot be had is refused, as `_listing_at`'s is."""
        with self._checked_out(rev):
            report = self._playwright_report([], listing=True)
        unloaded = playwright_load_errors(report)
        if unloaded:
            errors = "; ".join(f"{where}: {error}" for where, error in sorted(unloaded.items()))
            raise Refused(f"Playwright cannot list the tests at {rev[:12]}: {errors}")
        return report

    def _skipped_at(self, rev: str, files: List[str]) -> set:
        """The tests of `files` that are skipped when run at `rev`. Builds the app there, then HEAD's again."""
        with self._checked_out(rev):
            self._prepare_browser()
            results = self._playwright(files, listing=False)
        self._prepare_browser()
        return {name for name, status in results.items() if status == "skipped"}

    def _green_browser(self, base: str, red: str, files: List[str]) -> Tuple[List[str], List[str]]:
        """The problems of the specs `files` at HEAD against what the red commit lists of them, and the red commit's new
        tests that passed."""
        self._prepare_browser()
        at_red = self._playwright_listing_at(red)
        specs = {file[len("tests/") :] for file in files}
        listed = {name for name in playwright_results(at_red) if spec_of(name) in specs}
        new = listed - set(playwright_results(self._playwright_listing_at(base)))
        code, report = self._playwright_run(files, listing=False)
        results = playwright_results(report)
        problems = [f"Playwright: {name} fails" for name, status in sorted(results.items()) if status in _FAILED]
        errors = playwright_load_errors(report)
        problems += [f"Playwright: {where}: {error}" for where, error in sorted(errors.items())]
        if not errors:  # an error empties the report: each test would be named again
            problems += [f"Playwright: the test {name} did not run" for name in sorted(listed - set(results))]
            skipped = {name for name in listed - playwright_declared_skips(at_red) if results.get(name) == "skipped"}
            if skipped:
                skipped -= self._skipped_at(red, files)
            problems += [f"Playwright: the test {name} is skipped" for name in sorted(skipped)]
        if code and not problems:
            problems.append(f"Playwright: `npx playwright test` exits {code} with no failure named")
        return problems, sorted(name for name in new if results.get(name) in _PASSED)

    def _prepare_browser(self) -> None:
        for recipe in ("build", "server", "e2e-fixtures"):
            with self._locked():
                code, out = self._tool(["just", recipe], self.repo)
            if code != 0:
                raise Refused(f"`just {recipe}` fails: {_last_error(out)}")

    @staticmethod
    def _builds_rust(paths: List[str]) -> bool:
        """Whether a change to `paths` can change what the Rust tests are or do."""
        return any(
            p.endswith((".rs", ".bzl")) or Path(p).name == "BUILD.bazel" or p.startswith("third_party/") for p in paths
        )

    @staticmethod
    def _specs(paths: List[str]) -> List[str]:
        return sorted(p[len("tests/e2e/") :] for p in paths if glob("tests/e2e/tests/*.spec.ts", p))

    def red(self, base: str) -> Report:
        self._ready()
        base, red = self.git("rev-parse", base), self.git("rev-parse", "HEAD")
        if base == red or not self._is_ancestor(base, red):
            raise Refused(f"HEAD {red[:12]} is not a commit after the base {base[:12]}")
        report = Report("red")
        changed = self._changed(base, red)
        rust = self._builds_rust(changed)
        specs = self._specs(changed)
        # Any change under tests/e2e/ touches the browser tests. One that is not a spec (a helper every spec imports, the
        # fixtures, the configuration, the packages) can change any spec's outcome; the tiers and the notes cannot,
        # and every new spec is listed in the tiers.
        browser = [p for p in changed if p.startswith("tests/e2e/")]
        shared = any(
            not glob("tests/e2e/tests/*.spec.ts", p) and p != "tests/e2e/tiers.json" and not p.endswith(".md") for p in browser
        )
        report.problems += self._completeness()
        if browser:
            self._prepare_browser()

        # What the base has, listed in the same worktree.
        rust_before = self._listing_at(base) if rust else (set(), set(), set())
        browser_before: set = set()
        if browser:
            with self._checked_out(base):
                browser_before = set(self._playwright([], listing=True))

        if rust:
            try:
                found, new = self._red_rust(rust_before)
            except _Unjudged as why:
                report.problems += why.said(
                    "Rust: the tests do not compile at the red commit: add the new API as signatures with todo!() bodies"
                )
            else:
                report.problems += found
                report.new_tests += new
        if browser:
            listing = self._playwright_report([], listing=True)
            # One file that does not load empties Playwright's whole listing: say which and why, and judge nothing
            # else from a listing that holds no test.
            unloaded = playwright_load_errors(listing)
            if unloaded:
                report.problems += [f"Playwright: {spec} does not load: {error}" for spec, error in sorted(unloaded.items())]
                return report
            listed = set(playwright_results(listing))
            # A test of the base the red commit no longer lists is gone, in whichever spec it was.
            report.problems += [f"Playwright: the test {name} is gone" for name in sorted(browser_before - listed)]
            # Run every spec after a shared change; otherwise the specs that gain a test and the changed specs that
            # still hold one, since an unchanged spec with unchanged helpers runs as it did at the base.
            listed_specs = {spec_of(n) for n in listed}
            changed_specs = {spec[len("tests/") :] for spec in specs}
            to_run = listed_specs if shared else ({spec_of(n) for n in listed - browser_before} | changed_specs) & listed_specs
            if to_run:
                files = [] if shared else sorted("tests/" + spec for spec in to_run)
                results = self._playwright(files, listing=False)
                before = {name for name in browser_before & listed if spec_of(name) in to_run}
                found, new = judge_red(before, results, "Playwright")
                report.problems += found
                report.new_tests += new
        if not report.new_tests and not report.problems:
            report.problems.append("the red commit adds no test")
        return report

    def green(self, base: str, red: str) -> Report:
        self._ready()
        base, red, head = self.git("rev-parse", base), self.git("rev-parse", red), self.git("rev-parse", "HEAD")
        if head == red or not self._is_ancestor(red, head):
            raise Refused(f"the red commit {red[:12]} is not an earlier commit of HEAD {head[:12]}")
        report = Report("green")

        changed = self._changed(red, head)
        for path in sorted(changed):
            if is_guarded(path):
                report.problems.append(f"{path}: changed since the red commit, and only the test-writer may change it")
            elif path.endswith(".rs") and self._blocks_at(red, path) != self._blocks_at(head, path):
                report.problems.append(f"{path}: a #[cfg(test)] block changed since the red commit")

        report.problems += self._completeness()
        red_changed = self._changed(base, red)
        try:
            found, new = self._green_rust(base if self._builds_rust(red_changed) else None, red)
            report.problems += found
            report.new_tests += new
        except _Unjudged as why:
            report.problems += why.said("Rust: the tests do not compile with warnings denied")
        else:
            # Without `--config=erase`, as CI's wasm job: boxed views can let through a type error that what ships has.
            code, out = self._bazel("build", "--config=ci", "--platforms=//bazel/triples:wasm", *WASM_TARGETS)
            if code != 0:
                report.problems.append("the wasm32 build fails: " + _last_error(out))
        for cmd in (["just", "format-check"], ["scripts/check-version.sh", "--unchanged", base]):
            with self._locked() if cmd[0] == "just" else nullcontext():  # the recipe runs Bazel
                code, out = self._tool(cmd, self.repo)
            if code != 0:
                report.problems.append(f"`{' '.join(cmd)}` fails: {_last_error(out)}")

        # A spec the red commit removed has nothing to run.
        specs = [s for s in self._specs(red_changed) if self.git("ls-tree", "--name-only", red, "--", f"tests/e2e/{s}")]
        if specs:
            found, new = self._green_browser(base, red, specs)
            report.problems += found
            report.new_tests += new
        return report

    def docs(self, base: str) -> Report:
        self._ready(database=False)
        base, head = self.git("rev-parse", base), self.git("rev-parse", "HEAD")
        if base == head or not self._is_ancestor(base, head):
            raise Refused(f"HEAD {head[:12]} is not a commit after the base {base[:12]}")
        report = Report("docs")
        changed = sorted(self._changed(base, head))
        report.pages = changed

        def exists(path: str) -> bool:
            return (self.repo / path).is_file()

        missing = set()
        for path in changed:
            if is_guarded(path):
                report.problems.append(f"{path}: a check or the factory's own file, which the documentation flow may not change")
            elif any(glob(pattern, path) for pattern in SITE_CONFIGURATION):
                report.problems.append(
                    f"{path}: the documentation site's configuration, code or dependencies, which the documentation flow may not change"
                )
            elif not is_documentation(path):
                report.problems.append(f"{path}: not documentation, and the documentation flow changes only documentation")
            pair = other_language(path)
            if pair and exists(path) != exists(pair[0]):
                missing.add((path, *pair) if exists(path) else (pair[0], path, "fr-CA" if path.startswith(DOCS_FR) else "English"))
        for present, absent, language in sorted(missing):
            report.problems.append(f"{present}: its {language} page {absent} is missing")

        if any(p.startswith("website/") for p in changed):
            checks = (
                (DOCS_PRETTIER, "tests/e2e", "the Prettier check of website/ fails", _last_error),
                (DOCS_BUILD, "website", "the documentation site does not build", build_error),
            )
            for cmd, folder, failure, cause in checks:
                code, out = self._tool(list(cmd), self.repo / folder)
                if code != 0:
                    report.problems.append(f"{failure}: {cause(out)}")
        return report

    def _modes(self, a: str, b: str) -> Dict[str, Tuple[str, str]]:
        """Each path changed from a to b, with git's mode of it at a and at b."""
        # Without renames, `--raw` gives two fields a path: ":<mode> <mode> <object> <object> <status>", then the path.
        fields = self._diff(a, b, "--raw")
        return {path: tuple(entry.lstrip(":").split()[:2]) for entry, path in zip(fields[::2], fields[1::2])}

    def accept_scope(self, base: str) -> Report:
        """Whether the product owner may accept what HEAD changes since the base; what git cannot read is refused."""

        def read(path: str) -> Tuple[Optional[str], Optional[str]]:
            try:
                return self._exact(base, path), self._exact(head, path)
            except UnicodeDecodeError:
                raise Refused(f"{path} is not text, so it cannot be compared")

        try:
            self._ready(database=False)
            base, head = self.git("rev-parse", "--verify", f"{base}^{{commit}}"), self.git("rev-parse", "HEAD")
            if base == head or not self._is_ancestor(base, head):
                raise Refused(f"HEAD {head[:12]} is not a commit after the base {base[:12]}")
            modes = self._modes(base, head)
        except (subprocess.CalledProcessError, OSError, UnicodeDecodeError) as why:
            detail = getattr(why, "stderr", None) or str(why)
            raise Refused(f"git cannot read the change: {detail.strip()}")
        return Report("accept-scope", problems=accept.scope_problems(list(modes), read, version_only, modes))

    def verdict(self, verdict_file: Path, folder: Path) -> Report:
        """Whether the product owner's verdict of HEAD carries its proof, from its scratch folder."""
        try:
            self._ready(database=False)
            head = self.git("rev-parse", "HEAD")
            root = Path(self.git("rev-parse", "--show-toplevel"))
        except (subprocess.CalledProcessError, OSError) as why:
            detail = getattr(why, "stderr", None) or str(why)
            raise Refused(f"git cannot read the worktree: {detail.strip()}")
        if not os.path.isdir(folder):  # False, never an error, for a link loop or a name no file can have
            raise Refused(f"--folder is not a directory: {folder}")
        try:
            scratch, root = Path(folder).resolve(), root.resolve()
            overlaps = _holds(root, scratch) or _holds(scratch, root)
        except (OSError, ValueError, RuntimeError) as why:
            raise Refused(f"--folder cannot be compared with the worktree: {why}")
        if overlaps:
            raise Refused(f"--folder {scratch} is in the worktree {root}, or holds it: a judgment's scratch folder is apart")
        try:
            verdict = accept.read_verdict(Path(verdict_file))
        except (OSError, ValueError, RecursionError) as why:
            raise Refused(f"the verdict cannot be read as JSON: {why}")
        return Report("verdict", problems=accept.verdict_problems(verdict, head, scratch, Path(verdict_file)))

    # ---- a resolved conflict --------------------------------------------------------------------------------------

    def resolved(self, base: str, old: str) -> Report:
        """Whether HEAD, the branch rebased from `old` onto `base`, kept both sides' tests and checks; what git cannot
        read is refused."""
        with _history_as_made():
            return self._resolved(base, old)

    def _resolved(self, base: str, old: str) -> Report:
        try:
            # A grafts file gives a commit other parents, and no setting turns it off.
            if os.path.lexists(self.repo / self.git("rev-parse", "--git-path", "info/grafts")):
                raise Refused("the repository has a grafts file, which rewrites the history to judge from: remove it")
            self._ready(database=False)
            base, old = (self.git("rev-parse", "--verify", f"{rev}^{{commit}}") for rev in (base, old))
            head = self.git("rev-parse", "HEAD")
            if head == base or not self._is_ancestor(base, head):
                raise Refused(f"HEAD {head[:12]} is not a commit after the base {base[:12]}")
            history = _Resolution(self, self._old_base(base, old), old, base, head)
            report = Report("resolved")
            report.problems += history.tests_lost()
            report.problems += history.checks_changed()
            report.problems += history.left_unresolved()
            report.problems += self._red_commits_changed(base, old, head)
        except (subprocess.CalledProcessError, OSError, UnicodeDecodeError) as why:
            detail = getattr(why, "stderr", None) or str(why)
            detail = detail.decode("utf-8", "replace") if isinstance(detail, bytes) else detail
            raise Refused(f"git cannot read the history: {detail.strip()}")
        cmd = ["scripts/check-version.sh", "--unchanged", base]
        code, out = self._tool(cmd, self.repo)
        if code != 0:
            report.problems.append(f"`{' '.join(cmd)}` fails: {_last_error(out)}")
        return report

    def _commits(self, base: str, tip: str, *options: str) -> List[Tuple[str, List[str]]]:
        """The commits of `base..tip`, oldest first, each with its `Factory-Red:` lines (none: not a red commit). Read
        from the message's lines: git's own trailers miss one that a blank line parts from the lines under it."""
        shas = self.git("rev-list", "--reverse", "--topo-order", *options, f"{base}..{tip}").split()
        return [(sha, _RED_LINE.findall(self.git("log", "-1", "--format=%B", sha))) for sha in shas]

    def _red_commits_changed(self, base: str, old: str, head: str) -> List[str]:
        """Rule 4: the resolution's red commits are the branch's, each holding what it held. The red proof runs at one
        of them, so a test changed there and put back by a later commit would be proved in the real one's place."""
        merges = self.git("rev-list", "--reverse", "--topo-order", "--merges", f"{base}..{head}").split()
        if merges:
            return [f"{sha[:12]}: a merge commit, which a rebase does not make" for sha in merges]
        # A rebase leaves merge commits out, so the branch's own are left out of what it had.
        was, now = self._commits(base, old, "--no-merges"), self._commits(base, head)
        reds_was, reds_now = [c for c in was if c[1]], [c for c in now if c[1]]
        if len(reds_now) != len(reds_was):
            return [f"the history has {len(reds_now)} red commits, and had {len(reds_was)} before the rebase"]
        problems = []
        first_was, first_now = (sum(1 for _ in takewhile(lambda c: c[1], commits)) for commits in (was, now))
        if first_now != first_was:
            problems.append(
                f"the history starts with {first_now} red commits, and started with {first_was} before the rebase"
            )
        for (before, lines_before), (after, lines_after) in zip(reds_was, reds_now):
            name = f"red commit {after[:12]} (was {before[:12]})"
            if lines_after != lines_before:
                problems.append(f"{name}: its Factory-Red line is not the one it had")
            # From where this one left main: a branch that merged main into itself left it more than once.
            history = _Resolution(self, self._old_base(base, before), before, base, after)
            problems += [f"{name}: {found}" for found in history.tests_lost() + history.checks_changed()]
        return problems

    def _old_base(self, base: str, old: str) -> str:
        """Where the branch left main before the rebase. An `old` that cannot be that branch's head is refused: judged
        against itself, anything would pass."""
        if self._is_ancestor(base, old):
            raise Refused(f"--old {old[:12]} is already on the base {base[:12]}: it is not the head from before the rebase")
        try:
            found = self.git("merge-base", "--all", old, base).split()
        except subprocess.CalledProcessError as why:
            if why.returncode != 1:  # 1: the two have no common commit
                raise
            found = []
        if len(found) != 1:
            raise Refused(f"--old {old[:12]} and the base {base[:12]} have no single common commit to judge from")
        if found[0] == old:
            raise Refused(f"--old {old[:12]} is in the base's history: it holds no change of its own")
        return found[0]

    def _line_changes(self, before: str, after: str) -> Tuple[Counter, Counter]:
        """The lines a minimal diff from one text to the other adds and removes, each with how often. A line moved is
        one removed and one added. No setting of git's or attribute of the repository changes what is compared."""

        def blob(text: str) -> str:
            cmd = ["git", "hash-object", "-w", "--stdin", "--no-filters"]
            done = subprocess.run(cmd, cwd=self.repo, check=True, capture_output=True, input=text.encode("utf-8"))
            return done.stdout.decode("ascii").strip()

        cmd = [
            "git", "diff", "--text", "--no-ext-diff", "--no-textconv", "--no-color", "--diff-algorithm=myers",
            "--minimal", "--no-indent-heuristic", "--unified=0", blob(before), blob(after),
        ]
        lines = subprocess.run(cmd, cwd=self.repo, check=True, capture_output=True).stdout.split(b"\n")
        first = next((i for i, line in enumerate(lines) if line.startswith(b"@@")), len(lines))
        added = Counter(line[1:] for line in lines[first:] if line.startswith(b"+"))
        removed = Counter(line[1:] for line in lines[first:] if line.startswith(b"-"))
        return added, removed

    def _clean_merge(self, old_base: str, old: str, base: str) -> Optional[str]:
        """What git makes of the branch's change and main's, when it merges them with no conflict; else None."""
        with tempfile.TemporaryDirectory() as tmp:
            names = []
            for name, text in (("base", base), ("old-base", old_base), ("old", old)):
                (Path(tmp) / name).write_bytes(text.encode("utf-8"))
                names.append(name)
            done = subprocess.run(["git", "merge-file", "-p", *names], cwd=tmp, capture_output=True)
        # Above 0 it counts the conflicts; text git takes for binary ends it too.
        return done.stdout.decode("utf-8") if done.returncode == 0 else None

    # ---- files at a commit ----------------------------------------------------------------------------------------

    def _mutants_ready(self) -> Path:
        """The cargo-mutants binary at `MUTANTS_VERSION`: the main checkout's, else the one on PATH; else a refusal."""
        main = mutants_binary()
        found = main if main.is_file() else shutil.which("cargo-mutants")
        where = f"{main} nor on PATH"
        if found is None:
            raise Refused(f"cargo-mutants {MUTANTS_VERSION} is not at {where}: run `{MUTANTS_INSTALL}` in the main checkout")
        code, out = self.run([str(found), "mutants", "--version"], self.repo)
        if code != 0 or f"cargo-mutants {MUTANTS_VERSION}" not in out:
            raise Refused(
                f"cargo-mutants {MUTANTS_VERSION} is not at {found} ({_last_error(out)}): in the main checkout, run `{MUTANTS_INSTALL}`"
            )
        return Path(found)

    def faults(self, faults_file: Path, scratch: Optional[Path] = None, lister: Optional[fl.Lister] = None) -> Report:
        """The plan's faults against a checkout, before the plan is posted: every file, function and message there, each
        entry yielding a fault, no more entries than the limit. Builds nothing. The stub workspace that lists Rust's faults
        is written in `scratch` (a temporary folder when None); `lister` stands in for cargo-mutants."""
        spec = self._spec(faults_file)
        binary = self._mutants_ready() if spec.get("rust") else None
        made, problems = self._make_faults(spec, binary, scratch, lister)
        report = Report("faults", problems=problems)
        for entry, found in made:
            report.proof.append(f"entry: {entry.kind} {entry.file} {entry.name}: {_count(len(found), 'fault')}")
        if len(made) > LIMITS["native"]:
            report.problems.append(f"{len(made)} entries: more than the {LIMITS['native']} faults a native test can be proved against")
        return report

    def _make_faults(
        self, spec: dict, binary: Optional[Path], scratch: Optional[Path], lister: Optional[fl.Lister]
    ) -> Tuple[List[Tuple[fl.Entry, List[fl.Fault]]], List[str]]:
        """The plan's faults made from the checkout, and the problems of its entries; a lister that cannot run refuses."""
        with tempfile.TemporaryDirectory(prefix="faults-") if scratch is None else nullcontext(scratch) as folder:
            if lister is None and binary is not None:
                env = {"PATH": f"{binary.parent}{os.pathsep}{os.environ.get('PATH', '')}"}
                lister = fl.lister(self.repo, Path(folder), env)
            try:
                made, problems = fl.make(self.repo, spec, lister or (lambda files: []))
            except (OSError, ValueError, fl.SpecError, subprocess.TimeoutExpired) as why:
                if isinstance(why, subprocess.TimeoutExpired):
                    what = f"timed out after {why.timeout:g} s"
                elif isinstance(why, FileNotFoundError):
                    what = f"could not run ({why})"
                elif isinstance(why, json.JSONDecodeError):
                    what = f"gave no JSON ({why})"
                else:
                    what = f"failed ({why})"
                if isinstance(why, fl.SpecError):  # the lister's own words: `cargo mutants --list failed: …`
                    what = str(why).removeprefix("cargo mutants --list ")
                raise Refused(
                    f"`cargo mutants --list` {what}: is cargo-mutants {MUTANTS_VERSION} installed? in the main checkout, run `{MUTANTS_INSTALL}`"
                ) from None
        return made, problems

    def _special_modes(self, base: str, head: str, changed: List[str]) -> Tuple[List[str], List[str]]:
        """What git stores that is not a file's text: a symbolic link (what it holds is its target, and the compiler and
        Bazel read what it points to), a submodule, and a mode that changes (the executable bit) of a file that exists.
        None is taken, anywhere; the other changed paths are given back."""
        modes = self._modes(base, head)
        problems, rest = [], []
        for path in sorted(changed):
            old, new = modes.get(path, (_ABSENT, _ABSENT))
            if "120000" in (old, new):
                problems.append(f"{path}: a symbolic link, which the tests flow does not take: the compiler and Bazel read what it points to")
            elif "160000" in (old, new):
                problems.append(f"{path}: a submodule, which the tests flow does not take")
            elif old != new and _ABSENT not in (old, new):
                problems.append(f"{path}: its mode changes ({old} to {new}), which the tests flow may not do")
            else:
                rest.append(path)
        return problems, rest

    def _binary_files(self, base: str, head: str, changed: List[str]) -> Tuple[List[str], List[str]]:
        """The files that are not text, judged without reading them, and the changed paths that are text. A file added
        to a test folder is an addition; a changed or removed one, one elsewhere, and a Rust file that is no text, are
        not tests this gate can judge."""
        problems, text = [], []
        for path in sorted(changed):
            had, before = self._blob(base, path)
            has, after = self._blob(head, path)
            if not ((had and before is None) or (has and after is None)):
                text.append(path)
            elif path.endswith(".rs"):
                problems.append(f"{path}: a Rust file that is not UTF-8 text, which the gate cannot read")
            elif path.startswith("tests/e2e/"):
                problems.append(f"{path}: browser tests, which the tests flow cannot prove yet")
            elif is_tests_flow_check(path):
                problems.append(f"{path}: a check or what decides what one runs, which the tests flow may not change")
            elif path.startswith("website/") or is_documentation(path):
                problems.append(f"{path}: documentation, which the tests flow may not change")
            elif is_test_file(path):
                if had:
                    problems.append(f"{path}: an existing test fixture is changed or gone")
            else:
                problems.append(f"{path}: a binary file, which is not a test, and the tests flow changes only tests")
        return problems, text

    def _only_tests(self, base: str, head: str, changed: List[str]) -> List[str]:
        """Rule 1: every changed file is a test, or test code, or a module only tests declare. Nothing that decides what a
        check runs, no browser test (the flow cannot prove one yet), no documentation."""
        problems = []
        for path in sorted(changed):
            before, after = self._show(base, path), self._show(head, path)
            if path in TESTS_FLOW_FILES:
                continue
            elif path.startswith("tests/e2e/"):
                problems.append(f"{path}: browser tests, which the tests flow cannot prove yet")
            elif is_tests_flow_check(path):
                problems.append(f"{path}: a check or what decides what one runs, which the tests flow may not change")
            elif path.startswith("website/") or is_documentation(path):
                problems.append(f"{path}: documentation, which the tests flow may not change")
            elif is_test_file(path):
                continue
            elif path.endswith(".rs") and before is not None:
                if after is None or _squash(without_test_code(before)) != _squash(without_test_code(after)):
                    problems.append(f"{path}: product code changed, and only test code (#[cfg(test)]) may")
            elif path.endswith(".rs") and after is not None and (
                not _squash(without_test_code(after)) or self._declared_for_tests(head, path)
            ):
                continue
            else:
                problems.append(f"{path}: not a test, and the tests flow changes only tests")
        return problems

    def _tests_kept(self, base: str, head: str, changed: List[str]) -> List[str]:
        """Rule 2: every test of the base is in the head with the same text (attributes included: not ignored)."""
        problems = []
        for path in sorted(changed):
            before = self._show(base, path)
            if before is None:
                # A file the head adds is all added code, and a module declared in an old file brings it in.
                added = self._show(head, path)
                if path.endswith(".rs") and added is not None:
                    whole = is_test_file(path) or self._declared_for_tests(head, path)
                    problems += _new_file_problems(path, added, whole)
                continue
            if not path.endswith(".rs"):
                # What an old test reads from a test folder (golden files, fixtures) is as much its own as its text.
                if is_test_file(path) and not is_tests_flow_check(path):
                    problems.append(f"{path}: an existing test fixture is changed or gone")
                continue
            after = self._show(head, path) or ""
            left = Counter(text for _, text in test_functions(after))
            gone = set()
            for name, text in test_functions(before):
                if left[text]:
                    left[text] -= 1
                else:
                    gone.add(name)
                    problems.append(f"{path}: the existing test {name} is changed or gone")
            # And what they stand on, where each is: the helpers of a test module, the whole of a file only tests
            # compile (`_kept_items`).
            whole = is_test_file(path) or self._declared_for_tests(base, path)
            problems += [p for p in _kept_items(path, before, after, whole) if not any(f"test {name} is" in p for name in gone)]
        return problems

    def _tests_rust(self, base: str) -> Tuple[List[str], List[str]]:
        """Rules 3 and 4: the problems of the tests at HEAD, listed and run as the green gate does (warnings denied)
        against the base's listing, and the new tests: the listing of HEAD less the base's."""
        labels_base, names_base, ignored_base = self._listing_at(base)
        labels, names, _ = self._listing("--config=ci")
        results = self._run_tests("--config=ci")
        problems = _targets_gone(labels_base, labels)
        problems += [f"Rust: {name} fails" for name, outcome in sorted(results.items()) if outcome == "failed"]
        kept = {name: outcome for name, outcome in results.items() if name in names}
        problems += judge_kept(names_base, ignored_base, kept)
        unnamed = {name for name in results if name.endswith(f"::{ITSELF}")}
        problems += _unlike_listing(names, results, unnamed)
        new = sorted(names - names_base)
        # A new test that ran ignored proves nothing (one that did not run is `_unlike_listing`'s, one that failed is said above).
        problems += [f"Rust: the new test {name} is ignored" for name in new if name in results and results[name] not in _PASSED | _FAILED]
        return problems, new

    def tests(
        self,
        base: str,
        faults_file: Path,
        proved: Optional[str] = None,
        brief: bool = False,
        lister: Optional[fl.Lister] = None,
        take: bool = False,
    ) -> Report:
        """The tests flow's gate: rules 1 to 4, then the proof (`_prove_native`). The plan's faults are read first, so that
        a plan that is missing or malformed refuses at once; with `take` their file is then deleted, before anything of the
        branch runs. It passes only with a proof."""
        spec = self._spec(faults_file, take)
        self._ready()
        self._no_note()
        base, head = self.git("rev-parse", base), self.git("rev-parse", "HEAD")
        if base == head or not self._is_ancestor(base, head):
            raise Refused(f"HEAD {head[:12]} is not a commit after the base {base[:12]}")
        report = Report("tests")
        changed = self._changed(base, head)

        # Rules 1 and 2, from the history alone.
        report.problems, changed = self._special_modes(base, head, changed)
        found, changed = self._binary_files(base, head, changed)
        report.problems += found
        report.problems += self._only_tests(base, head, changed)
        report.problems += self._tests_kept(base, head, changed)
        if report.problems:
            return report

        # Rules 3 and 4.
        report.problems += self._completeness()
        try:
            found, new = self._tests_rust(base)
        except _Unjudged as why:
            report.problems += why.said("Rust: the tests do not compile with warnings denied")
            return report
        report.problems += found
        for cmd in (["just", "format-check"], ["scripts/check-version.sh", "--unchanged", base]):
            with self._locked() if cmd[0] == "just" else nullcontext():  # the recipe runs Bazel
                code, out = self._tool(cmd, self.repo)
            if code != 0:
                report.problems.append(f"`{' '.join(cmd)}` fails: {_last_error(out)}")
        if not new and not report.problems:
            report.problems.append("the branch adds no test")
        if report.problems:
            return report
        report.new_tests = new
        self._prove_new(base, head, report, spec, proved, new, changed, lister)
        return report.brief() if brief else report

    # ---- the proof by faults ------------------------------------------------------------------------------------------
    #
    # What the proof is: a new test counts as a catch only when it RAN and FAILED under a fault, `bazel test` rebuilding
    # the target it belongs to from the faulted file. Skipped, unbuilt and unselected is "not run"; a fault that does not
    # build is `no_compile`; a test Bazel killed at its time limit is `hung`.
    #
    # What it does not do (Task 3's residual risks, which the proof cannot see): an old test weakened through state the
    # new tests share with it in one process (the environment, the working folder, statics, files, a panic hook) still
    # passes with the same result, so nothing here notices it; nor is a fault caught by a test of another crate (see
    # `_owns`) or by a test whose text reads files (`_READS`, which is a text rule and misses a product helper that reads
    # a file on the test's behalf, a path built at run time through a name the pattern does not know, and a test the
    # added text of which is not found among the changed Rust files).

    def _prove_new(
        self,
        base: str,
        head: str,
        report: Report,
        spec: dict,
        proved: Optional[str],
        new: List[str],
        changed: List[str],
        lister: Optional[fl.Lister],
    ) -> None:
        """Runs the proof for the new tests and adds what it finds to `report`: nothing passes without it. `proved` is the
        head an earlier proof was made at; the faults are not run again when it still holds."""
        kept = self._proof_kept(base, head, proved, spec) if proved else "no earlier proof"
        notes = []
        if proved and kept is None:
            notes.append(f"the faults were run at {proved}: the branch is the same since, but for the version lines, and no faulted file changed")
        elif proved:
            notes.append(f"the faults run again: {kept}")
        made: List[Tuple[fl.Entry, List[fl.Fault]]] = []
        if kept is not None:
            binary = self._mutants_ready() if spec.get("rust") and lister is None else None
            made, spec_problems = self._make_faults(spec, binary, None, lister)
            if spec_problems:
                report.problems += [f"the plan's faults: {p}" for p in spec_problems]
                return
        proof = _Proof(
            new, added=lambda test: self._added_texts(base, head, changed, test), readers=lambda test: self._readers(base, test)
        )
        self._note(head=head, fault=None)
        self._keep_note = False
        try:
            with _stopping():
                self._prove_native(new, made, proof, report, prove=kept is not None)
        finally:
            # The note goes only when the worktree is shown to be as it was: a restore that failed, or a Bazel that was not
            # shown to have stopped, leaves it for the next gate to refuse on.
            try:
                clean = not self.git("status", "--porcelain", "--untracked-files=all")
            except subprocess.CalledProcessError:
                clean = False
            if clean and not self._keep_note:
                self.note_path().unlink(missing_ok=True)
        if report.problems or kept is None:
            report.proof = notes
            return
        for test in new:
            if not proof.caught[test]:
                report.problems.append(f"the new test {test} catches none of the {_count(proof.ran[test], 'fault')} run")
        if not any(proof.ran.values()):
            report.problems.append("no fault ran under Bazel: nothing is proved")
        report.proof = notes + proof.lines()

    def note_path(self) -> Path:
        """Where the tests gate notes the fault it holds: in the worktree's git folder, outside the worktree."""
        return Path(self.git("rev-parse", "--absolute-git-dir")) / "factory-faults.json"

    def _note(self, **fields: Optional[str]) -> None:
        path = self.note_path()
        note = json.loads(path.read_text(encoding="utf-8")) if path.exists() else {}
        note.update(fields)
        path.write_text(json.dumps(note), encoding="utf-8")

    def _no_note(self) -> None:
        path = self.note_path()
        if not path.exists():
            return
        try:
            note = json.loads(path.read_text(encoding="utf-8"))
        except ValueError:
            note = {}
        held = note.get("fault") or "no file (it stopped between faults)"
        raise Refused(
            f"a tests gate was stopped while it held a fault in {held}: put that file back "
            f"(`git -C {self.repo} checkout -- <file>`), then delete {path}"
        )

    def _proof_kept(self, base: str, head: str, proved: str, spec: dict) -> Optional[str]:
        """None when the proof made at `proved` holds for `head`: the branch's commits are the same but for the version
        lines, and no file the plan faults changed between the two bases. Otherwise why the faults run again. (It trusts the
        caller that a proof was made at `proved`: the gate keeps no record of its own.)"""
        try:
            proved = self.git("rev-parse", "--verify", f"{proved}^{{commit}}")
        except subprocess.CalledProcessError:
            return f"{proved} is not a commit of this repository"
        old_base = self.git("merge-base", proved, base)
        moved = [f for f in sorted({e.file for e in fl.entries(spec)}) if self.git("diff", "--name-only", old_base, base, "--", f)]
        if moved:
            return f"{', '.join(moved)} changed between the two bases"
        if self._patch(old_base, proved) != self._patch(base, head):
            return "the branch's changes differ from those proved, beyond the version lines"
        return None

    def _patch(self, a: str, b: str) -> List[str]:
        out = self.git("diff", a, b, "--", ".", *[f":(exclude){f}" for f in accept.VERSION_FILES])
        return [re.sub(r"^@@ .*? @@", "@@", line) for line in out.splitlines() if not line.startswith("index ")]

    def _added_texts(self, base: str, head: str, changed: List[str], test: str) -> List[str]:
        """The text of each test function named as `test` that the branch adds, from the changed Rust files, and then every
        `use` statement the branch adds in them (a test is judged by what its module brings in as well: `use std::fs::read;`
        in a module, `read(..)` in the test). The latter are the whole branch's, not the test's: a branch that adds such a `use`
        has all its new tests refused, which is the price of not parsing Rust. None when the test's own text is not found."""
        leaf = test.split("::", 1)[1].rsplit("::", 1)[-1]
        found, uses = [], []
        for path in changed:
            if not path.endswith(".rs"):
                continue
            after = self._show(head, path)
            if after is None:
                continue
            before = self._show(base, path) or ""
            old = Counter(text for _, text in test_functions(before))
            for name, text in test_functions(after):
                if old[text] > 0:
                    old[text] -= 1
                elif name == leaf:
                    found.append(text)
            seen = Counter(_USE.findall(without_comments(before)))
            for statement in _USE.findall(without_comments(after)):
                if seen[statement] > 0:
                    seen[statement] -= 1
                else:
                    uses.append(statement)
        return found + uses if found else []

    def _readers(self, base: str, test: str) -> Tuple[set, set]:
        """What reads files in the crate a new test belongs to, as the base has it (every .rs file of its package, test-only code
        included: CityLoom's `guard_sources` is). Depth: the closure over the calls of `readers_of`, within those files; what
        reaches a reader only through another crate or a dependency is not seen. With the std types the crate uses (`std_types_of`)."""
        package = test.split("::", 1)[0].removeprefix("//").split(":", 1)[0]
        if package not in self._reader_cache:
            listed = self.git("ls-tree", "-r", "--name-only", base, "--", package or ".")
            sources = [src for path in listed.splitlines() if path.endswith(".rs") and (src := self._show(base, path)) is not None]
            self._reader_cache[package] = (readers_of(sources), std_types_of(sources))
        return self._reader_cache[package]

    def _owns(self, label: str, path: str) -> bool:
        """Whether `path` is compiled into the target of `label`: it is in the label's package, and no package of its own
        (a BUILD file) lies between. Only then does a fault there rebuild what the test runs."""
        package = label.removeprefix("//").split(":", 1)[0]
        if package and not path.startswith(package + "/"):
            return False
        folder = Path(path).parent
        while folder != Path(package) and folder != Path("."):
            if any((self.repo / folder / name).is_file() for name in ("BUILD.bazel", "BUILD")):
                return False
            folder = folder.parent
        return True

    def _fault_run(self, test: str) -> str:
        """One new test run alone (`--test_arg=<name> --test_arg=--exact`) on the checkout as it is: `ok` or `failed` (it ran),
        `hung` (Bazel killed it at its time limit, or the build and run outlived `BUILD_TIMEOUT + NATIVE_TIMEOUT` and the
        gate killed them), `skipped` (the target), `no_compile` (the target does not build), `missing` (the selector ran no
        such test, or it was ignored) or `crashed` (Bazel, or its output, unreadable or cached, retried or flaky: none of
        which is a clean run)."""
        label, name = test.split("::", 1)
        with tempfile.TemporaryDirectory() as tmp:
            events = Path(tmp) / "events.json"
            try:
                code, _ = self._bazel(
                    "test", "--config=erase", "--nocache_test_results", f"--test_timeout={NATIVE_TIMEOUT}",
                    f"--build_event_json_file={events}", label, f"--test_arg={name}", "--test_arg=--exact",
                    timeout=BUILD_TIMEOUT + NATIVE_TIMEOUT,
                )
            except KeyboardInterrupt:
                # Stopped by a signal: `run` killed the client, not the server. Wait for it as after a timeout, so that the file
                # is not put back under a build; a Bazel that does not settle leaves the note. The handler is one-shot: no
                # further signal interrupts this.
                try:
                    self._settle()
                except Refused:
                    pass
                raise
            if code == TIMED_OUT:
                self._settle()
                return "hung"
            if code not in (0, 1, 3):  # 1: does not build; 3: a test fails
                return "crashed"
            try:
                target = read_events(events, {label})[label]
                if target.status in ("skipped", "not_built"):
                    return "skipped" if target.status == "skipped" else "no_compile"
                if target.timed_out:
                    return "hung"
                if target.flaky:
                    return "crashed"
                outcome = bazel_results.results(target).get(test)
            except ValueError:
                return "crashed"
        return outcome if outcome in ("ok", "failed") else "missing"

    def _settle(self) -> None:
        """After a run was killed, waits until Bazel's server is idle again. The kill takes the client and its group, not the
        server (a session of its own), which may still be building the faulted file when it is put back. `bazel info` is the
        cheap command that needs the server: its client waits for the lock the running command holds, so it returns when that is
        over; it is bounded by `SETTLE_TIMEOUT`, and when it is not over by then the note is kept and the gate refuses
        (`bazel shutdown` would also do it, but it throws away the analysis cache the next fault runs rely on). The flag
        `--experimental_guard_against_concurrent_changes` is not passed: it is not the same on every Bazel, and an option
        Bazel does not know would refuse every run."""
        held, self._keep_note = self._keep_note, True  # kept first: `_bazel` itself may refuse (exit 2 or 127)
        code, _ = self._bazel("info", "workspace", timeout=SETTLE_TIMEOUT)
        if code != 0:
            raise Refused(f"Bazel did not stop after a run was killed (`bazel info` exit {code}): the faulted file may still be read; the note is kept")
        self._keep_note = held

    def _deadline_passed(self, phase: dict) -> bool:
        now = self.clock()
        if "start" not in phase:
            phase["start"] = now
            return False
        return now - phase["start"] > DEADLINE

    @staticmethod
    def _ordered(made: List[Tuple[fl.Entry, List[fl.Fault]]], keep: Callable[[fl.Fault], bool]) -> List[fl.Fault]:
        """The faults in the order they are run: in turn, one from each entry of the plan, then the next of each."""
        groups = [[f for f in found if keep(f)] for _, found in made]
        return fl.take(groups, sum(len(g) for g in groups))

    def _neutral(self, path: str) -> fl.Fault:
        """A change to a file that leaves what it does as it was: a comment line added at its end. It changes the file's size,
        its date and its hash, and nothing a test of behaviour can see."""
        text = fl.read_text(self.repo / path)
        comment = "# the control run: no change of behaviour\n" if path.endswith(".ftl") else "// the control run: no change of behaviour\n"
        return fl.Fault("control", path, "", "append a comment", len(text), len(text), "\n" + comment)

    def _control(self, judged: List[str], faults: List[fl.Fault], report: Report, phase: dict) -> set:
        """The control run: each new test is run, for each file the faults change, under a change that leaves its behaviour
        as it was (`_neutral`), and must pass. A test that fails there depends on the file, not on what it does: it reads it,
        by whatever route (`std::fs`, a size, a date, a hash, a helper), so its catches prove nothing. One run for each file
        and test. It cannot see a test that reads the file's text and asserts on it (that stays the text rules')."""
        refused: set = set()
        skipped: set = set()  # files whose control did not start in time: the faults there are left out
        for file in dict.fromkeys(f.file for f in faults):
            if self._deadline_passed(phase):
                skipped.add(file)
                continue
            owners = [t for t in judged if self._owns(t.split("::", 1)[0], file)]
            self._note(fault=file)
            with fl.applied(self.repo, self._neutral(file)):
                outcomes = {test: self._fault_run(test) for test in owners if test not in refused}
            self._note(fault=None)
            for test, outcome in outcomes.items():
                if outcome == "ok":
                    continue
                refused.add(test)
                if outcome == "failed":
                    report.problems.append(f"the new test {test} reads files, so its catches prove nothing")
                else:
                    report.problems.append(f"the new test {test} does not pass under a change that leaves its behaviour as it was ({outcome})")
        return skipped

    def _prove_native(self, tests: List[str], made: List[Tuple[fl.Entry, List[fl.Fault]]], proof: "_Proof", report: Report, prove: bool) -> None:
        """Each new test is run alone `REPEATS` times (all must pass), then once under a change that leaves behaviour as it was
        (`_control`), then under each fault (up to `LIMITS`, none starting after `DEADLINE`): the fault applied, the target
        rebuilt and the pending tests (fewer than `CAUGHT_ENOUGH` catches) run, a catch run again (it counts only when it fails
        `CATCH_RUNS` times in a row), the file put back. Faults in test files and in crates no new test is in are skipped before the limit counts."""
        judged = []
        for test in tests:
            reason = proof.refusal(test)
            if reason:
                report.problems.append(reason)
            else:
                judged.append(test)
        phase: dict = {}  # the solo runs, the controls and the faults share the one deadline
        for test in judged:
            for attempt in range(REPEATS):
                if self._deadline_passed(phase):
                    report.problems.append(f"the new test {test} could not be repeated in time")
                    break
                outcome = self._fault_run(test)
                if outcome != "ok":
                    if attempt and outcome == "failed":
                        report.problems.append(f"the new test {test} is not repeatable")
                    else:
                        report.problems.append(f"the new test {test} does not pass when it runs alone ({outcome})")
                    break
        if report.problems or not prove:
            return

        def keep(fault: fl.Fault) -> bool:
            if is_test_file(fault.file):  # a fault in test code is no fault of the product
                proof.in_tests.append(fault.name)
                return False
            if not any(self._owns(t.split("::", 1)[0], fault.file) for t in judged):
                proof.unowned.append(fault.name)
                return False
            return True

        faults = self._ordered(made, keep)
        proof.left_out += [f.name for f in faults[LIMITS["native"] :]]
        faults = faults[: LIMITS["native"]]
        # (the controls are at most one for each fault of the limit)
        late = self._control(judged, faults, report, phase)
        if report.problems:
            return
        for fault in faults:
            if fault.file in late or self._deadline_passed(phase):
                proof.left_out.append(fault.name)
                continue
            owners = [t for t in judged if self._owns(t.split("::", 1)[0], fault.file)]
            pending = [t for t in owners if len(proof.caught[t]) < CAUGHT_ENOUGH]
            if not pending:
                proof.not_run += 1
                continue
            self._note(fault=fault.file)
            with fl.applied(self.repo, fault):
                outcomes = {test: self._fault_run(test) for test in pending}
                for test, outcome in outcomes.items():
                    if outcome == "failed" and any(self._fault_run(test) != "failed" for _ in range(CATCH_RUNS - 1)):
                        outcomes[test] = "flaky"  # a catch counts only when the fault fails the test every one of CATCH_RUNS runs
            self._note(fault=None)
            proof.record(fault, outcomes)

    def _spec(self, faults_file: Path, take: bool = False) -> dict:
        """The faults of a plan, or a refusal: a file that is not there, not JSON or not a plan's faults. With `take` the file
        is deleted once read, and one that cannot be deleted refuses."""
        try:
            text = Path(faults_file).read_text(encoding="utf-8")
            if take:
                try:
                    Path(faults_file).unlink()
                except OSError as why:
                    raise Refused(f"the plan's faults: the file cannot be taken away ({why})") from None
            return fl.read_spec(text)
        except (OSError, UnicodeDecodeError, fl.SpecError) as why:
            raise Refused(f"the plan's faults: {why}") from None

    def _blob(self, rev: str, path: str) -> Tuple[bool, Optional[str]]:
        """Whether the file is there at `rev`, and its text: None when it is not UTF-8 text (or holds a NUL)."""
        # `cat-file blob`, not `show`: `show` reads `[`, `*` and `?` of a path that is not there as a pattern, and finds an
        # empty file; a symbolic link would give its target, which `_special_modes` refuses before anything is read.
        shown = subprocess.run(["git", "cat-file", "blob", f"{rev}:{path}"], cwd=self.repo, capture_output=True)
        if shown.returncode != 0:
            return False, None
        try:
            return True, None if b"\0" in shown.stdout else shown.stdout.decode("utf-8")
        except UnicodeDecodeError:
            return True, None

    def _show(self, rev: str, path: str) -> Optional[str]:
        """The text of a file at `rev`; None when it is not there, or not text (`_blob` tells which)."""
        return self._blob(rev, path)[1]

    def _exact(self, rev: str, path: str) -> Optional[str]:
        """As `_show`, but the blob as it is: UTF-8 whatever the locale, and no line ending translated."""
        shown = subprocess.run(["git", "cat-file", "blob", f"{rev}:{path}"], cwd=self.repo, capture_output=True)
        return shown.stdout.decode("utf-8") if shown.returncode == 0 else None

    def _declared_for_tests(self, rev: str, path: str) -> bool:
        """Whether a Rust file is a module its parent declares for tests alone (`#[cfg(test)] mod <name>;`)."""
        file = Path(path)
        name, folder = (file.parent.name, file.parent.parent) if file.stem == "mod" else (file.stem, file.parent)
        for parent in (folder / "mod.rs", folder.with_suffix(".rs"), folder / "lib.rs", folder / "main.rs"):
            src = self._show(rev, parent.as_posix())
            if src and any(re.search(r"\bmod\s+" + re.escape(name) + r"\s*;", src[a:b]) for a, b in test_items(src, items_only=True)):
                return True
        return False

    def _blocks_at(self, rev: str, path: str) -> List[str]:
        shown = subprocess.run(["git", "cat-file", "blob", f"{rev}:{path}"], cwd=self.repo, capture_output=True, text=True)
        return cfg_test_blocks(shown.stdout) if shown.returncode == 0 else []


_RED_LINE = re.compile(r"(?m)^Factory-Red: \S+$")  # the line that makes a commit a red one, as the runbooks grep it
_ABSENT = "000000"  # git's mode of a path that is not there
_ORDINARY = ("100644", "100755")  # not a link (120000) nor a submodule (160000)
_CONFLICT_MARKERS = ("<" * 7 + " ", ">" * 7 + " ")


class Stopped(KeyboardInterrupt):
    """The gate was told to stop by a signal; `main` ends it as an ordinary stop (exit 128 + the signal), not a traceback."""

    def __init__(self, signum: int):
        super().__init__(f"stopped by signal {signum}")
        self.signum = signum


@contextmanager
def _stopping() -> Iterator[None]:
    """While a fault is applied, SIGTERM and SIGINT raise `Stopped` once, so that the `finally`s that put the file back and
    take the note away run; a further signal while they run is ignored (it would tear the restore). The handlers are put
    back after. A kill the process cannot catch (SIGKILL, a power cut) still leaves the note, which the next gate refuses on."""
    fired: List[int] = []

    def stop(signum: int, frame: object) -> None:
        if not fired:
            fired.append(signum)
            raise Stopped(signum)

    try:
        saved = {sig: signal.signal(sig, stop) for sig in (signal.SIGTERM, signal.SIGINT)}
    except ValueError:  # not the main thread: there are no handlers to install
        yield
        return
    try:
        yield
    finally:
        for sig, handler in saved.items():
            signal.signal(sig, handler)


_WORD = re.compile(r"\b[A-Za-z_]\w*\b")
_PATH_WORDS = {"use", "std", "core", "alloc", "fs", "process", "env", "path", "os", "self", "super", "crate", "as", "pub"}
_ITEM = re.compile(r"\b(fn|mod)\s+([A-Za-z_]\w*)")


def _calls(names: set) -> Optional["re.Pattern[str]"]:
    """One pattern for a call of any of `names`: `name(`, `name::` or `name!` not after a `.` (a method: the receiver's type is
    unknown, so a method call is never taken for one of a reader), or `::name` (a path)."""
    if not names:
        return None
    alt = "|".join(sorted(map(re.escape, names), key=len, reverse=True))
    return re.compile(rf"(?:(?<![.\w])(?:{alt})\s*(?:\(|::|!)|::\s*(?:{alt})\b)")


def _code_only(src: str) -> str:
    """The source with comments and strings blanked: what is called, and no word of a string or a comment."""
    return "".join(c if keep or c == "\n" else " " for c, keep in zip(src, code_mask(src)))


def readers_of(sources: List[str]) -> set:
    """The names of the functions and inline modules of these Rust sources (one crate's) that read files: whose body (comments
    aside) reads (`_reads`), calls a name that a reading `use` brings in (a lowercase name, or any name after `as`), or calls
    another reader (to any depth, within these sources). Calls are read by their syntax (`_calls`): a word in a string, a type
    or a method is no call. `#[test]` functions are items like any other (a new test that calls an old test that reads files
    is refused: the simpler rule, and it costs no more refusals than dropping them); only `mod tests` itself is left out.
    A name is all there is: two items of one name are one, so a reader's name taints every call of that name, resolved by no
    path (`m::f(` is taken as `f`). The readers are the test-only code and the product items that read files or reach one."""
    cleaned = [without_comments(src) for src in sources]
    defined = {name for clean in cleaned for name in _DEFINED.findall(clean)}
    items = []
    for clean in cleaned:
        mask = code_mask(clean)
        code = _code_only(clean)
        std = _std_here(clean) - defined
        imported = set()
        for stmt in _USE.findall(clean):
            if _reads(stmt, std):
                imported |= {w for w in _WORD.findall(stmt) if w[0].islower()}
                imported |= set(re.findall(r"\bas\s+([A-Za-z_]\w*)", stmt))
        into = _calls(imported - _PATH_WORDS)
        for found in _ITEM.finditer(clean):
            kind, name = found.groups()
            if not mask[found.start()] or (kind == "mod" and name == "tests"):
                continue
            end = item_end(clean, mask, found.start())
            items.append((name, _reads(clean[found.start() : end], std), code[found.start() : end], into))
    readers: set = set()
    grown = True
    while grown:
        grown = False
        reaching = _calls(readers)
        for name, reads, body, into in items:
            if name in readers:
                continue
            if reads or (into and into.search(body)) or (reaching and reaching.search(body)):
                readers.add(name)
                grown = True
    return readers


# What a new test may not hold, whatever it asserts: a test that reads files (the product's own source through `std::fs`,
# its size or its date through `std::path`, `include_str!`) can "catch" every fault without running the faulted code. This
# is the second net, a text rule over comment-stripped text (`without_comments`); the first is the control run
# (`_control`), which does not depend on how the read is spelled.
_STD = r"(?:std|core|alloc)"
_READS = re.compile(
    rf"\b{_STD}\s*::\s*(?:fs|process|env|path|os)\b"  # any use of those modules of std, `use` or full path
    r"|\bfs\s*::|\binclude(?:_str|_bytes)?\s*!|\bread_to_string\b|\bread_dir\b|\bOpenOptions\b|\bCARGO_MANIFEST_DIR\b"
    r"|\bfrom_path\b|\bReaderBuilder\b|\bcsv\s*::"  # a crate that reads a file by its path
    r"|\b(?:File|Command)(?:\s*>?\s*::|\s+as\b)"  # whatever the crate defines or imports under those names, and a rename of one
    r"|\b(?:symlink_)?metadata\s*\(|\bcanonicalize\s*\(|\benv\s*::\s*(?:vars?|var_os|args|current_dir|current_exe|temp_dir)\b"
)
_USE = re.compile(r"\buse\b[^;]*;")
# The std types whose `::` is a read (`Path::new`): only where the name is std's (see `std_types_of`). `File::` and `Command::`
# are not here but in `_READS`: a crate's own `Command` enum, a glob import or `tokio::fs::File` must not switch them off.
_STD_TYPES = {"Path", "PathBuf"}
_DEFINED = re.compile(r"\b(?:struct|enum|trait|type|union)\s+([A-Za-z_]\w*)")


def _reads(text: str, std_types: set) -> bool:
    """Whether the text reads files: `_READS`, or `::` of a std type the crate uses (`std_types_of`), as `Path::new`."""
    if _READS.search(text):
        return True
    return bool(std_types) and re.search(rf"\b(?:{'|'.join(sorted(std_types))})\s*>?\s*::", text) is not None


def _std_here(clean: str) -> set:
    """The std types a source brings in with a `use` of std, core or alloc."""
    return {w for stmt in _USE.findall(clean) if re.search(rf"\b{_STD}\s*::", stmt) for w in _WORD.findall(stmt)} & _STD_TYPES


def std_types_of(sources: List[str]) -> set:
    """The std types (`Path`, `PathBuf`) that these sources of one crate use from std and the crate does not define itself:
    a `Path::new` is a read only where `Path` is std's."""
    cleaned = [without_comments(src) for src in sources]
    defined = {name for clean in cleaned for name in _DEFINED.findall(clean)}
    return set().union(*(_std_here(clean) for clean in cleaned)) - defined if cleaned else set()



class _Proof:
    """What the faults showed, test by test and fault by fault. `added` gives the text the branch adds for a test."""

    def __init__(
        self, tests: List[str], added: Callable[[str], List[str]] = lambda test: [], readers: Callable[[str], Tuple[set, set]] = lambda test: (set(), set())
    ):
        self.tests = tests
        self.added = added
        self.readers = readers
        self.caught: Dict[str, List[str]] = {t: [] for t in tests}
        self.ran: Dict[str, int] = {t: 0 for t in tests}  # runs that were a pass or a fail (or a hang), nothing less
        self.uncaught: List[str] = []
        self.no_compile: List[str] = []
        self.hung: List[str] = []
        self.crashed: List[str] = []
        self.skipped: List[str] = []
        self.flaky: List[str] = []
        self.unmatched: List[str] = []
        self.unowned: List[str] = []
        self.in_tests: List[str] = []
        self.left_out: List[str] = []
        self.not_run = 0

    def refusal(self, test: str) -> Optional[str]:
        """Why this test's catches cannot count, or None: it reads files, or its text is not found to judge."""
        texts = self.added(test)
        if not texts:
            return f"the new test {test}: its text is not among the changed files, so its catches prove nothing"
        readers, std_types = self.readers(test)
        if any(_reads(without_comments(text), std_types) for text in texts):
            return f"the new test {test} reads files, so its catches prove nothing"
        leaf = test.split("::", 1)[1].rsplit("::", 1)[-1]
        code = _code_only(re.sub(rf"\bfn\s+{re.escape(leaf)}\b", " ", " ".join(without_comments(t) for t in texts)))
        if (calling := _calls(readers)) and calling.search(code):
            name = next(n for n in sorted(readers) if (one := _calls({n})) and one.search(code))
            return f"the new test {test} calls {name}, which reads files, so its catches prove nothing"
        return None

    def record(self, fault: fl.Fault, outcomes: Dict[str, str]) -> None:
        for test, outcome in outcomes.items():
            if outcome in ("ok", "failed", "hung", "flaky"):
                self.ran[test] += 1
            if outcome == "failed":
                self.caught[test].append(fault.name)
            elif outcome == "hung":
                self.hung.append(f"{fault.name} ({test})")
            elif outcome == "flaky":
                self.flaky.append(f"{fault.name} ({test})")
            elif outcome == "crashed":
                self.crashed.append(f"{fault.name} ({test})")
            elif outcome == "missing":
                self.unmatched.append(f"{test} under {fault.name}")
            elif outcome in ("skipped", "no_compile"):
                where = self.skipped if outcome == "skipped" else self.no_compile
                if fault.name not in where:
                    where.append(fault.name)
        if all(o == "ok" for o in outcomes.values()):
            self.uncaught.append(fault.name)

    def lines(self) -> List[str]:
        """The report's lines: each test and the faults it caught, then the faults by what came of them."""
        lines = []
        for test in self.tests:
            found = self.caught[test]
            if not found:
                lines.append(f"caught nothing: {test}")
            else:
                lines.append(f"caught: {test}: {_count(len(found), 'fault')}, the first: " + "; ".join(found[:CAUGHT_ENOUGH]))
        lines += [f"not caught by any new test: {f}" for f in self.uncaught]
        lines += [f"did not compile: {f}" for f in self.no_compile]
        lines += [f"hung: {f}" for f in self.hung]
        lines += [f"failed once and passed on a re-run: {f}" for f in self.flaky]
        lines += [f"crashed: {f}" for f in self.crashed]
        lines += [f"not run, the target was skipped: {f}" for f in self.skipped]
        lines += [f"not run, no test matched the selector: {f}" for f in self.unmatched]
        lines += [f"not run, no new test is in the crate of: {f}" for f in self.unowned]
        lines += [f"not run, it is in a test file: {f}" for f in self.in_tests]
        if self.left_out:
            lines.append(f"left out by the limit: {_count(len(self.left_out), 'fault')}: " + "; ".join(self.left_out))
        if self.not_run:
            lines.append(f"not run, every new test had caught three: {_count(self.not_run, 'fault')}")
        return lines


class _Resolution:
    """A rebased conflict as the history shows it: the old base, the branch's head before the rebase (`old`), the new
    base and the resolution (`head`); or the same of one red commit (`old`) and the one it became (`head`). Whether two of them have a path the same (content and mode) is git's own list of
    what changed between them."""

    def __init__(self, gate: Gate, old_base: str, old: str, base: str, head: str):
        self.gate = gate
        self.revisions = (old_base, old, base, head)
        self.branch = gate._modes(old_base, old)
        self.main = gate._modes(old_base, base)
        self.ours = gate._modes(base, head)  # what the resolved branch changes
        self.not_old = set(gate._changed(old, head))
        self.sides_differ = set(gate._changed(old, base))
        # Where only main changed a path and HEAD has main's, every rule holds as it is, so those are left unread.
        self.paths = sorted({*self.branch, *self.ours})
        self._texts: Dict[Tuple[str, str], Optional[str]] = {}

    def modes(self, path: str) -> Tuple[str, str, str, str]:
        """git's mode of the path at each of the four revisions."""
        old_base = (self.branch.get(path) or self.main.get(path) or self.ours[path])[0]
        old = self.branch[path][1] if path in self.branch else old_base
        base = self.main[path][1] if path in self.main else old_base
        head = self.ours[path][1] if path in self.ours else base
        return old_base, old, base, head

    def text(self, which: int, path: str) -> Optional[str]:
        """The path's text at one of the four revisions: empty when it is not there (a link's is its target), None
        when it is a submodule or not UTF-8."""
        mode, rev = self.modes(path)[which], self.revisions[which]
        if mode == _ABSENT:
            return ""
        if mode == "160000":
            return None
        if (rev, path) not in self._texts:
            try:
                found = self.gate._exact(rev, path)
            except UnicodeDecodeError:
                self._texts[rev, path] = None
            else:
                if found is None:
                    raise Refused(f"git cannot read {path} at {rev[:12]}")
                self._texts[rev, path] = found
        return self._texts[rev, path]

    def texts(self, path: str) -> List[Optional[str]]:
        return [self.text(which, path) for which in range(4)]

    def tests_lost(self) -> List[str]:
        """Rule 1: each test is in the resolution as often as main's copies the branch did not remove, and the branch's
        own that main did not add too."""
        problems = []
        for path in self.paths:
            if path.endswith(".rs"):
                read = test_functions
            elif glob("tests/e2e/tests/**/*.spec.ts", path):
                read = playwright_tests
            else:
                continue
            texts = self.texts(path)
            if None in texts:
                problems.append(f"{path}: is not UTF-8 text, so its tests cannot be read")
                continue
            old_base, old, base, head = (Counter(read(text)) for text in texts)
            expected = (base - (old_base - old)) + ((old - old_base) - (base - old_base))
            for name in sorted({name for name, _ in expected - head}):
                problems.append(f"{path}: the test {name} is not as the branch or main left it")
        return problems

    def checks_changed(self) -> List[str]:
        """Rule 2: each guarded file or other check, and each other Rust file's test code, differs from main's only by
        the branch's own change. A Rust file declared for tests, or one whose test code cannot be told apart, is judged
        whole."""
        problems = []
        for path in self.paths:
            if is_guarded(path) or any(glob(pattern, path) for pattern in RESOLVED_CHECKS):
                kept = self._file_kept(path)
            elif not path.endswith(".rs"):
                continue
            elif self._judged_whole(path):
                kept = self._file_kept(path)
            else:
                kept = self._test_items_kept(path)
            if not kept:
                problems.append(f"{path}: differs from main by more than the branch's own change")
        return problems

    def _judged_whole(self, path: str) -> bool:
        if any(mode not in (_ABSENT, *_ORDINARY) for mode in self.modes(path)) or None in self.texts(path):
            return True
        return any(self.gate._declared_for_tests(rev, path) for rev in self.revisions)

    def _file_kept(self, path: str) -> bool:
        if path not in self.main:
            return path not in self.not_old  # the branch's
        if path not in self.branch or path not in self.sides_differ:
            return path not in self.ours  # main's
        old_base, old, base, head = modes = self.modes(path)
        if any(mode not in (_ABSENT, *_ORDINARY) for mode in modes):
            return False
        if head != (old if old != old_base else base):
            return False
        texts = self.texts(path)
        if None in texts:
            return False
        if self._same_lines(*texts):
            return True
        # A merge of a file that a side does not have would take no mode or deletion into account.
        return _ABSENT not in (modes[1], modes[2]) and self._merged_cleanly(*texts)

    def _test_items_kept(self, path: str) -> bool:
        old_base, old, base, head = (items_for_tests(text) for text in self.texts(path))
        if base == old_base:
            return head == old
        if old in (old_base, base):
            return head == base
        texts = ["".join(item + "\n" for item in items) for items in (old_base, old, base, head)]
        return self._same_lines(*texts) or self._merged_cleanly(*texts)

    def _same_lines(self, old_base: str, old: str, base: str, head: str) -> bool:
        """Whether the resolution changes main's lines just as the branch changed the old base's."""
        return self.gate._line_changes(base, head) == self.gate._line_changes(old_base, old)

    def _merged_cleanly(self, old_base: str, old: str, base: str, head: str) -> bool:
        """Whether the resolution is git's own merge of the two, one with no conflict: where both added the same line,
        it is there once, and so changes main's lines less than the branch changed the old base's."""
        return self.gate._clean_merge(old_base, old, base) == head

    def left_unresolved(self) -> List[str]:
        """Rule 3: no file that differs from main's holds a conflict marker. One that cannot be searched for them is
        passed only when it is the branch's as it was."""
        problems = []
        for path in sorted(self.ours):
            mode = self.modes(path)[3]
            if mode == _ABSENT:
                continue
            text = self.text(3, path) if mode in _ORDINARY else None
            if text is not None:
                if any(line.startswith(_CONFLICT_MARKERS) for line in text.split("\n")):
                    problems.append(f"{path}: a conflict marker is left")
            elif path in self.not_old:
                what = "not UTF-8 text" if mode in _ORDINARY else "not an ordinary file"
                problems.append(f"{path}: neither the branch's nor main's, and {what}, so it cannot be checked")
        return problems


def _holds(outer: Path, inner: Path) -> bool:
    """Whether the resolved folder `inner` is the folder `outer` or is in it. By the files themselves, not their names:
    a file system that ignores case (macOS's) has more than one name for each."""
    return any(at.samefile(outer) for at in (inner, *inner.parents))


def _bazel_error(output: str) -> str:
    """The first error Bazel names: its last says only that the build did not complete."""
    return next((line.strip() for line in output.splitlines() if line.startswith("ERROR:")), _last_error(output))


def _count(n: int, word: str) -> str:
    return f"{n} {word}{'' if n == 1 else 's'}"


def _last_error(output: str) -> str:
    lines = [line for line in output.splitlines() if line.strip()]
    errors = [line for line in lines if line.lstrip().startswith("error")]
    return (errors or lines or ["no output"])[-1].strip()


_BOX = " \t│╰╭─▶×┌└├"


def build_error(output: str, limit: int = 12) -> str:
    """What a failed Docusaurus build says went wrong: from its first error on, without the box drawing, blank lines and
    stack frames that bury the cause, at most `limit` lines."""
    lines = [line.lstrip(_BOX) for line in output.splitlines()]
    start = next((i for i, line in enumerate(lines) if line.startswith(("[ERROR]", "Error"))), None)
    if start is None:
        return _last_error(output)
    kept = [line.rstrip() for line in lines[start:] if line.strip() and not line.startswith("at ")][:limit]
    return "\n    ".join(kept)


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("gate", choices=["red", "green", "docs", "accept-scope", "verdict", "tests", "faults", "resolved"])
    parser.add_argument("--main", required=True, help="the served repository's main checkout, where CI's rules are read")
    parser.add_argument("--repo", required=True, help="the issue's worktree (faults: the main checkout)")
    parser.add_argument("--base", help="where the branch started (origin/main); all but faults and verdict")
    parser.add_argument("--red", help="the red commit (green only)")
    parser.add_argument("--old", help="resolved: the branch's head before the rebase, as the PR had it")
    parser.add_argument("--verdict", help="verdict: the product owner's verdict, a JSON file")
    parser.add_argument("--lockfile", help="red and green: the MODULE.bazel.lock that Bazel is to see")
    parser.add_argument("--folder", help="verdict: the judgment's scratch folder, which its screenshots and scripts are in; faults: where the stub workspace is written (outside --repo)")
    parser.add_argument("--faults", help="tests and faults: the plan's ## Faults JSON, or the plan")
    parser.add_argument("--take-faults", action="store_true", help="tests: delete the --faults file once read, before anything of the branch runs")
    parser.add_argument("--proved", help="tests: the head the faults were last run at, kept over a rebase that changed nothing they rest on")
    parser.add_argument("--brief", action="store_true", help="tests: name no fault in the report (for the test-writer)")
    parser.add_argument("--report", help="tests: also write the full report to this file (with --brief, from the same run)")
    args = parser.parse_args(argv)
    if args.gate not in ("faults", "verdict") and not args.base:
        parser.error(f"{args.gate} needs --base")
    if args.gate in ("tests", "faults") and not args.faults:
        parser.error(f"{args.gate} needs --faults")
    if args.gate == "resolved" and not args.old:
        parser.error("resolved needs --old")
    if args.gate == "verdict" and not (args.verdict and args.folder):
        parser.error("verdict needs --verdict and --folder")
    try:
        ci.bind(Path(args.main))
    except Exception as why:  # a syntax error included: a traceback would exit 1, which reads as a "no"
        print(f"REFUSED {args.gate} gate: scripts/ci/ci_changes.py cannot be read from {args.main}: {why}")
        return 2
    try:
        if args.lockfile and not Path(args.lockfile).is_file():
            raise Refused(f"--lockfile is not a file: {args.lockfile}")
        gate = Gate(Path(args.repo), lockfile=args.lockfile)
        if args.gate == "red":
            report = gate.red(args.base)
        elif args.gate == "resolved":
            report = gate.resolved(args.base, args.old)
        elif args.gate == "docs":
            report = gate.docs(args.base)
        elif args.gate == "accept-scope":
            report = gate.accept_scope(args.base)
        elif args.gate == "verdict":
            report = gate.verdict(Path(args.verdict), Path(args.folder))
        elif args.gate == "tests":
            report = gate.tests(args.base, Path(args.faults), proved=args.proved, take=args.take_faults)
            if args.report:
                Path(args.report).write_text(report.text() + "\n", encoding="utf-8")
            if args.brief:
                report = report.brief()
        elif args.gate == "faults":
            report = gate.faults(Path(args.faults), Path(args.folder) if args.folder else None)
        else:
            if not args.red:
                parser.error("green needs --red")
            report = gate.green(args.base, args.red)
    except Refused as why:
        print(f"REFUSED {args.gate} gate: {why}")
        return 2
    except Stopped as why:
        print(f"STOPPED {args.gate} gate: {why}")
        return 128 + why.signum
    print(report.text())
    return 1 if report.problems else 0


if __name__ == "__main__":
    sys.exit(main())
