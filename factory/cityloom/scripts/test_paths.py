"""The protective path lists (`gate.py`, `accept.py`) against CityLoom's layout: what an automated product owner may not
accept and what an agent may not change."""

from __future__ import annotations

import os
import re
import subprocess
from pathlib import Path
from typing import List, Optional

import pytest

import accept
import gate
from ci import glob

# Entries that may match nothing in CityLoom: each refuses a file that would matter if a change added it.
MAY_BE_ABSENT = (
    "user.bazelrc",
    "REPO.bazel",
    "tools/**",
    ".claude/**",
    "**/.claude/**",
    # Stored data kept in a folder, or a migration split into one.
    "**/store/**",
    "crates/cityloom_project/src/project/migrate/**",
    # Catch-alls for agents' instructions and tools' configuration.
    "**/CLAUDE.local.md",
    "**/AGENTS.md",
    "**/.mcp.json",
    "**/.npmrc",
    "**/npm-shrinkwrap.json",
    "**/.cargo/**",
    "**/.gitattributes",
    "**/.gitmodules",
    "**/prettier.config.*",
    "**/jsconfig*.json",
    "**/.ignore",
    "**/.editorconfig",
    "**/clippy.toml",
    "**/.clippy.toml",
    # Catch-alls for dependencies, build output and deployment.
    "**/node_modules/**",
    "web/vendor/**",
    "web/pkg/**",
    "**/package.yaml",
    "**/.rustfmt.toml",
    "dockerfiles/**",
    "**/.railway*",
)


def _cityloom() -> Path:
    root = os.environ.get("CITYLOOM_ROOT")
    if not root:
        pytest.skip("set CITYLOOM_ROOT to a cityloom checkout to run this test")
    return Path(root)


def _tracked(root: Path) -> List[str]:
    out = subprocess.run(["git", "-C", str(root), "ls-files", "-z"], check=True, capture_output=True, text=True).stdout
    return [path for path in out.split("\0") if path]


def _scope(path: str, before: Optional[str] = "a\n", after: Optional[str] = "b\n") -> List[str]:
    modes = {path: ("000000" if before is None else "100644", "000000" if after is None else "100644")}
    return accept.scope_problems([path], lambda _: (before, after), gate.version_only, modes)


@pytest.mark.parametrize(
    ("path", "reason"),
    [
        ("crates/cityloom_account/src/lib.rs", "accounts"),
        ("crates/cityloom_share/src/lib.rs", "accounts"),
        ("crates/cityloom_sync/src/lib.rs", "accounts"),
        ("crates/cityloom_api/src/lib.rs", "accounts"),
        ("crates/cityloom_worker/src/lib.rs", "accounts"),
        ("crates/cityloom_store/src/lib.rs", "stored data"),
        ("crates/cityloom_store/migrations/0012_x.sql", "stored data"),
        ("crates/cityloom_city/src/city/store.rs", "stored data"),
        ("crates/cityloom_city/src/city/store/read.rs", "stored data"),
        ("crates/cityloom_project/src/project/migrate.rs", "stored data"),
        ("crates/streets/cityloom_streetmodel_builder/src/lib.rs", "deployment"),
        ("crates/streets/cityloom_streetsmodel/src/lib.rs", "deployment"),
        ("crates/transit/cityloom_transitmodel/src/lib.rs", "deployment"),
        ("crates/cityloom_editor/BUILD.bazel", "protected"),
        ("crates/cityloom_editor/src/defs.bzl", "protected"),
        ("crates/cityloom_editor/src/guard_sources.rs", "protected: a guard"),
        ("crates/cityloom_editor/src/ui_guard.rs", "protected: a guard"),
        ("crates/cityloom_shared/src/shared/contrast.rs", "protected: a guard"),
        ("crates/cityloom_editor/src/across/city_store.rs", "stored data"),
        ("crates/cityloom_editor/src/across/project_store.rs", "stored data"),
        ("crates/cityloom_editor/src/across/project_migration.rs", "stored data"),
        ("crates/cityloom_editor/src/across/project_freed_streets.rs", "stored data"),
        ("crates/cityloom_editor/src/across/sync_vm.rs", "accounts"),
        ("crates/cityloom_editor/src/across/sync_local.rs", "accounts"),
        ("crates/cityloom_editor/src/across/account_vm.rs", "accounts"),
        ("crates/cityloom_editor/src/across/shell_session.rs", "accounts"),
        ("crates/cityloom_editor/src/across/shell_page.rs", "accounts"),
        ("crates/cityloom_editor/src/across/project_home.rs", "accounts"),
        ("web/account.js", "accounts"),
        ("web/account.html", "accounts"),
        ("web/account.css", "accounts"),
        ("web/share.js", "accounts"),
        ("web/share.html", "accounts"),
        ("web/share.css", "accounts"),
        ("web/sw.js", "stored data"),
        ("web/boot.js", "stored data"),
        (".kiln/hooks/pre-implement.d/10-tiles", "protected"),
        ("crates/cityloom_shared/src/shared/platform.rs", "stored data"),
        ("crates/cityloom_shared/src/shared/scoped.rs", "stored data"),
        ("crates/cityloom_shared/src/shared/offline.rs", "stored data"),
        ("crates/cityloom_shared/src/shared/keeper.rs", "stored data"),
        ("crates/cityloom_shared/src/shared/ports.rs", "stored data"),
        ("crates/cityloom_shell/src/shell/session.rs", "accounts"),
        ("crates/cityloom_shell/src/shell/session_view.rs", "accounts"),
        ("crates/cityloom_shell/src/shell/share_view.rs", "accounts"),
        ("crates/cityloom_project/src/project/copies.rs", "accounts"),
        ("crates/cityloom_project/src/project/context.rs", "accounts"),
        ("crates/cityloom_presentation/src/presentation/offline.rs", "stored data"),
        ("crates/cityloom_city/src/city/records.rs", "accounts"),
        ("crates/cityloom_presentation/src/presentation/records.rs", "accounts"),
        ("crates/cityloom_project/src/project/records.rs", "accounts"),
        ("crates/cityloom_restriction/src/restriction/records.rs", "accounts"),
        ("crates/cityloom_standards/src/standards/records.rs", "accounts"),
        ("crates/cityloom_timeline/src/timeline/records.rs", "accounts"),
    ],
)
def test_accept_refuses_what_needs_the_user(path: str, reason: str) -> None:
    problems = _scope(path)
    assert len(problems) == 1 and reason in problems[0], problems


_VERSION = '"""The version."""\n\nVERSION = "2.2.0"\n'


def test_accept_lets_the_version_alone_change() -> None:
    assert _scope("version.bzl", _VERSION, _VERSION.replace("2.2.0", "2.3.0")) == []


@pytest.mark.parametrize(
    "after",
    [
        _VERSION.replace("The version", "Another"),
        _VERSION + 'load("//x.bzl", "y")\n',
        _VERSION.replace('"2.2.0"', '"2.3.0" + evil()'),
        _VERSION.replace('"2.2.0"', '"2.3.0\\"'),
        _VERSION + 'VERSION = "9.9.9"\n',
        None,
    ],
)
def test_accept_refuses_any_other_change_of_the_version_file(after: Optional[str]) -> None:
    assert _scope("version.bzl", _VERSION, after)


@pytest.mark.parametrize(
    "path",
    [
        "bazel/crate.bzl",
        ".bazelrc",
        ".bazelversion",
        ".bazelignore",
        "REPO.bazel",
        "user.bazelrc",
        "MODULE.bazel",
        "third_party/BUILD.bazel",
        "tools/bazel",
        "justfile",
        ".kiln/hooks/pre-implement.d/10-tiles",
        "crates/cityloom_editor/src/figures_guard.rs",
        "crates/cityloom_editor/src/guard_sources.rs",
        "crates/cityloom_shared/src/shared/contrast.rs",
    ],
)
def test_the_implementer_may_not_change_the_build_or_the_guards(path: str) -> None:
    assert gate.is_guarded(path)


def test_the_red_commit_may_only_add_to_the_slices() -> None:
    # A check like any other to every station but the test-writer, whose new entries of DEPENDS Kiln's import judges.
    assert gate.is_guarded("bazel/slices.bzl")
    assert "bazel/slices.bzl" in gate.RED_ADDITIONS


@pytest.mark.parametrize(
    "path",
    [
        "BUILD.bazel",
        "crates/cityloom_map/BUILD.bazel",
        "bazel/slices.bzl",
        "version.bzl",
        ".bazelrc",
        ".bazelversion",
        "MODULE.bazel",
        "MODULE.bazel.lock",
        "third_party/crates.lock",
    ],
)
def test_a_resolution_is_held_to_what_bazel_reads(path: str) -> None:
    assert any(glob(pattern, path) for pattern in gate.RESOLVED_CHECKS)


def test_every_pattern_matches_a_file() -> None:
    files = _tracked(_cityloom())
    patterns = [*gate.GUARDED, *gate.RED_ADDITIONS, *(p for p, _ in accept.PROTECTED), *(p for p, _ in accept.RISKY)]
    stale = [p for p in patterns if p not in MAY_BE_ABSENT and not any(glob(p, path) for path in files)]
    assert stale == []
    assert [p for p in MAY_BE_ABSENT if p not in patterns] == []


_BUILDER = "crates/streets/cityloom_streetmodel_builder"
_TEST_ONLY = re.compile(r"^_EDITOR = \[.*?^\]$", re.DOTALL | re.MULTILINE)
_CRATE_LABEL = re.compile(r'"//(crates/[^:"]+)')


def test_builder_dependencies_are_risky() -> None:
    """The builder and every crate it is built from, but for what only its parity example and tests use (`_EDITOR`):
    none of that is in what is deployed."""
    root = _cityloom()
    build = (root / _BUILDER / "BUILD.bazel").read_text(encoding="utf-8")
    assert "cityloom_library" in build
    # `_EDITOR` must stay what only the example and the tests take.
    for rule in re.findall(r"^cityloom_(?:library|binary)\(.*?^\)$", build, re.DOTALL | re.MULTILINE):
        assert "_EDITOR" not in rule
    found, pending = {_BUILDER}, set(_CRATE_LABEL.findall(_TEST_ONLY.sub("", build)))
    while pending:
        crate = pending.pop()
        found.add(crate)
        text = (root / crate / "BUILD.bazel").read_text(encoding="utf-8")
        pending |= set(_CRATE_LABEL.findall(text)) - found
    loose = [c for c in sorted(found) if not any(glob(p, f"{c}/src/lib.rs") for p, _ in accept.RISKY)]
    assert loose == []
