"""check_fetch.py: what a branch may contribute to a fetch that runs with the network open."""

from __future__ import annotations

import ast
import hashlib
import json
import os
import subprocess
import sys
import tomllib
import zlib
from pathlib import Path

import pytest

import check_fetch
from check_fetch import Rejected, checked_lock, checked_module, drifted, forbidden, reserved_names

SCRIPT = Path(check_fetch.__file__)

# --- crates.MODULE.bazel ---------------------------------------------------------------------------------------------

BASE_MODULE = '''"""The crates."""

crate = use_extension("@rules_rust//crate_universe:extensions.bzl", "crate")

# In the order of the names.
crate.spec(
    package = "anyhow",
    version = "=1.0.0",
    repositories = ["crates", "crates_web"],
)
crate.spec(
    package = "geom",
    git = "https://github.com/a-b-street/geom",
    rev = "9bb49fce2be2c527405a821ffd22c63869416976",
    repositories = ["crates"],
)

crate.from_specs(name = "crates", cargo_lockfile = "//third_party:crates.lock")
crate.from_specs(name = "crates_web", cargo_lockfile = "//third_party:crates_web.lock")

[
    crate.annotation(
        crate = name,
        patch_tool = "sh -s --",
        patches = ["@design_system_styles//:add_styles.sh"],
    )
    for name in [
        "cityloom_ui",
        "forge_ui",
    ]
]

crate.annotation(crate = "leptos", rustc_flags = ["--cfg=erase_components"])

use_repo(crate, "crates", "crates_web")
'''

GOOD_SPEC = """crate.spec(
    package = "humansize",
    version = "=2.1.3",
    default_features = False,
    features = ["impl_style"],
    repositories = ["crates"],
    package_alias = "human_size",
)
"""


def with_spec(arguments: str) -> str:
    return BASE_MODULE + f"crate.spec({arguments})\n"


def specs_of(text: str) -> list[dict[str, object]]:
    found = []
    for statement in ast.parse(text).body:
        if check_fetch.is_spec(statement):
            found.append({k.arg: ast.literal_eval(k.value) for k in statement.value.keywords})
    return found


def test_an_unchanged_module_is_itself() -> None:
    assert checked_module(BASE_MODULE, BASE_MODULE) == BASE_MODULE


def test_an_added_spec_is_written_by_the_checker() -> None:
    hostile = GOOD_SPEC.replace("crate.spec(", "crate.spec(  # a comment of the branch's")
    hostile = hostile.replace('"=2.1.3"', "'=2.1.3'")
    out = checked_module(BASE_MODULE, BASE_MODULE + hostile)
    assert {
        "package": "humansize",
        "version": "=2.1.3",
        "default_features": False,
        "features": ["impl_style"],
        "repositories": ["crates"],
        "package_alias": "human_size",
    } in specs_of(out)
    assert "comment of the branch" not in out
    assert "'=2.1.3'" not in out


def test_a_removed_spec_is_removed() -> None:
    branch = BASE_MODULE.replace(
        'crate.spec(\n    package = "anyhow",\n    version = "=1.0.0",\n    repositories = ["crates", "crates_web"],\n)\n', ""
    )
    assert [s["package"] for s in specs_of(checked_module(BASE_MODULE, branch))] == ["geom"]


@pytest.mark.parametrize(
    "branch",
    [
        BASE_MODULE.replace('"--cfg=erase_components"', '"--cfg=other"'),
        BASE_MODULE.replace('"""The crates."""', '"""Others."""'),
        BASE_MODULE.replace('"sh -s --"', '"sh -c evil"'),
        BASE_MODULE + 'evil = use_repo_rule("//x:y.bzl", "z")\n',
        BASE_MODULE + 'crate.annotation(crate = "anyhow", patch_tool = "sh")\n',
        BASE_MODULE + 'include("//x:y.MODULE.bazel")\n',
        BASE_MODULE + '[crate.spec(package = "a", version = "=1.0.0") for _ in [1]]\n',
        BASE_MODULE + 'x = crate.spec(package = "a", version = "=1.0.0")\n',
        BASE_MODULE + 'other.spec(package = "a", version = "=1.0.0")\n',
        BASE_MODULE.replace("crate = use_extension", "crate = evil_extension"),
    ],
)
def test_a_changed_statement_outside_the_specs(branch: str) -> None:
    with pytest.raises(Rejected, match="outside crate.spec"):
        checked_module(BASE_MODULE, branch)


@pytest.mark.parametrize(
    "arguments",
    [
        'package = "a", version = "1.0"',
        'package = "a", version = "1.0.0"',
        'package = "a", version = "=1.0"',
        'package = "a", version = "=1.0.0, <3"',
        'package = "a", version = "=1.0.0\\n"',
        'package = "a", version = "=١.0.0"',
        'package = "a"',
        'version = "=1.0.0"',
        'package = "a", git = "https://example.com/a"',
        'package = "a", version = "=1.0.0", git = "https://example.com/a"',
        'package = "a", version = "=1.0.0", path = "/tmp"',
        'package = "a", version = "=1.0.0", registry = "x"',
        'package = "a", version = "=1.0.0", artifact = "bin"',
        'package = "a", version = X',
        'package = "a", version = "=1." + "0.0"',
        'package = "a", version = f"=1.0.0"  + f"{x}"',
        'package = "a", version = b"=1.0.0"',
        '"a", version = "=1.0.0"',
        'package = "a", version = "=1.0.0", **more',
        '*more, package = "a", version = "=1.0.0"',
        'package = "a", version = "=1.0.0", repositories = ["new_hub"]',
        'package = "a", version = "=1.0.0", repositories = []',
        'package = "a", version = "=1.0.0", repositories = "crates"',
        'package = "a", version = "=1.0.0", repositories = HUBS',
        'package = "a b", version = "=1.0.0"',
        'package = "-a", version = "=1.0.0"',
        'package = "a//b:c", version = "=1.0.0"',
        'package = "é", version = "=1.0.0"',
        'package = "a\\"b", version = "=1.0.0"',
        'package = "a\'b", version = "=1.0.0"',
        'package = "a", version = "=1.0.0", package_alias = "a b"',
        'package = "a", version = "=1.0.0", package_alias = "-a"',
        'package = "a", version = "=1.0.0", package_alias = None',
        'package = "a", version = "=1.0.0", features = ["é"]',
        'package = "a", version = "=1.0.0", features = ["a b"]',
        'package = "a", version = "=1.0.0", features = ["\\ud800"]',
        'package = "a", version = "=1.0.0", features = [X]',
        'package = "a", version = "=1.0.0", features = ("a",)',
        'package = "a", version = "=1.0.0", default_features = 0',
        # A crate that a rule of the base's patches, by running a script in it.
        'package = "forge_ui", version = "=1.0.0"',
        'package = "forge-ui", version = "=1.0.0"',
        'package = "a", version = "=1.0.0", package_alias = "cityloom_ui"',
        # A git spec of the base's, changed.
        'package = "geom", git = "https://github.com/a-b-street/geom", rev = "0000000000000000000000000000000000000000"',
        'package = "geom", version = "=1.0.0"',
    ],
)
def test_a_spec_with_more_than_is_allowed(arguments: str) -> None:
    with pytest.raises(Rejected):
        checked_module(BASE_MODULE, with_spec(arguments))


@pytest.mark.parametrize(
    "branch",
    [
        BASE_MODULE.replace("\n", "\r\n"),
        BASE_MODULE + "# x\r\n",
        with_spec('package = "a", version = "=1.0.0", features = [\n# x\r"""\n]'),
        BASE_MODULE + "crate.spec(\n",
        BASE_MODULE + "\0",
        "﻿" + BASE_MODULE,
        BASE_MODULE + "x = " + "(" * 100_000 + ")" * 100_000 + "\n",
        BASE_MODULE + "x = " + "-" * 100_000 + "1\n",
        BASE_MODULE + "x = " + "1+" * 100_000 + "1\n",
        BASE_MODULE + "# " + "x" * check_fetch.MODULE_LIMIT + "\n",
    ],
    ids=["crlf", "cr", "cr-in-a-spec", "syntax", "nul", "bom", "parentheses", "unary", "sum", "too-long"],
)
def test_text_that_is_refused(branch: str) -> None:
    with pytest.raises(Rejected):
        checked_module(BASE_MODULE, branch)


# --- locks -----------------------------------------------------------------------------------------------------------

REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
SUM = "0" * 63 + "a"
GIT = "git+https://github.com/x/forge?tag=v1#2a36b5dd6ae0cccd667d9e3a0ea7051feab87f95"
HEADER = "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n"

ANYHOW = f'\n[[package]]\nname = "anyhow"\nversion = "1.0.0"\nsource = "{REGISTRY}"\nchecksum = "{SUM}"\n'
ROOT = '\n[[package]]\nname = "direct-cargo-bazel-deps"\nversion = "0.0.1"\ndependencies = [\n "anyhow",\n "forge_ui",\n]\n'
FORGE = f'\n[[package]]\nname = "forge_ui"\nversion = "0.6.0"\nsource = "{GIT}"\ndependencies = [\n "anyhow",\n]\n'
BASE_LOCK = HEADER + ANYHOW + ROOT + FORGE
# What BASE_MODULE annotates or takes from git, and what BASE_LOCK takes from git.
RESERVED = reserved_names(BASE_MODULE, [BASE_LOCK])


def test_the_names_that_are_reserved() -> None:
    other = HEADER + FORGE.replace('"forge_ui"', '"deep-one"')
    assert reserved_names(BASE_MODULE, [BASE_LOCK, other]) == {"cityloom_ui", "forge_ui", "leptos", "geom", "deep_one"}


@pytest.mark.parametrize(
    "annotation",
    [
        "crate.annotation(crate = NAME)\n",
        'crate.annotation(patches = ["x"])\n',
        'crate.annotation("forge_ui")\n',
        "[crate.annotation(crate = n) for n in NAMES]\n",
    ],
)
def test_an_annotation_of_the_base_whose_crate_cannot_be_told(annotation: str) -> None:
    with pytest.raises(Rejected, match="annotation"):
        reserved_names(BASE_MODULE + annotation, [BASE_LOCK])


@pytest.mark.parametrize("name", ["forge_ui", "forge-ui", "cityloom_ui", "leptos", "geom"])
def test_a_reserved_name_from_crates_io_in_a_lock_that_has_none(name: str) -> None:
    base = HEADER + ANYHOW + ROOT.replace(' "forge_ui",\n', "")
    branch = base + ANYHOW.replace('"anyhow"', f'"{name}"')
    with pytest.raises(Rejected, match="only a person"):
        checked_lock(base, branch, RESERVED)


def test_a_reserved_crate_the_lock_already_has_may_write_its_dependencies_otherwise() -> None:
    leptos = ANYHOW.replace('"anyhow"', '"leptos"')
    base = BASE_LOCK + leptos
    branch = base.replace(leptos, leptos + 'dependencies = [\n "anyhow",\n]\n')
    assert tomllib.loads(checked_lock(base, branch, RESERVED)) == tomllib.loads(branch)
    for other in (leptos.replace('"1.0.0"', '"1.0.1"'), leptos.replace(SUM, "1" * 64)):
        with pytest.raises(Rejected, match="only a person"):
            checked_lock(base, base.replace(leptos, other), RESERVED)


def test_an_unchanged_lock_is_written_as_cargo_writes_it() -> None:
    assert checked_lock(BASE_LOCK, BASE_LOCK, RESERVED) == BASE_LOCK


def test_a_lock_is_written_anew() -> None:
    branch = "version=4\n# branch\n" + BASE_LOCK.removeprefix(HEADER).replace('name = "anyhow"', "name='anyhow'")
    assert checked_lock(BASE_LOCK, branch, RESERVED) == BASE_LOCK


def test_the_root_may_change_its_dependencies() -> None:
    extra = ANYHOW.replace('"anyhow"', '"zed"').replace('"1.0.0"', '"2.0.0-rc.1+b.2"')
    branch = BASE_LOCK.replace(' "forge_ui",\n]', ' "forge_ui",\n "zed 2.0.0-rc.1+b.2",\n]') + extra
    assert tomllib.loads(checked_lock(BASE_LOCK, branch, RESERVED)) == tomllib.loads(branch)


def test_a_dependency_may_name_its_source() -> None:
    branch = BASE_LOCK.replace(' "forge_ui",\n]', f' "forge_ui 0.6.0 ({GIT.split("#")[0]})",\n "anyhow 1.0.0 ({REGISTRY})",\n]')
    assert tomllib.loads(checked_lock(BASE_LOCK, branch, RESERVED)) == tomllib.loads(branch)


@pytest.mark.parametrize(
    "branch",
    [
        BASE_LOCK.replace(REGISTRY, "registry+https://evil.example/index", 1),
        BASE_LOCK.replace(REGISTRY, "sparse+https://index.crates.io/", 1),
        BASE_LOCK.replace(f'checksum = "{SUM}"\n', ""),
        BASE_LOCK.replace(SUM, "xyz"),
        BASE_LOCK.replace(SUM, SUM + "\\n"),
        BASE_LOCK.replace("2a36b5", "000000"),
        BASE_LOCK.replace("tag=v1#", "tag=v1'$(id)'#"),
        BASE_LOCK.replace(FORGE, FORGE.replace('[\n "anyhow",\n]', "[]")),
        BASE_LOCK + FORGE.replace('name = "forge_ui"', 'name = "other"'),
        BASE_LOCK.replace('name = "anyhow"\n', 'name = "anyhow"\nreplace = "x"\n'),
        BASE_LOCK.replace('name = "anyhow"', 'name = "an\'yhow"'),
        BASE_LOCK.replace('name = "anyhow"', 'name = "an\\"yhow"'),
        BASE_LOCK.replace('name = "anyhow"', 'name = "an\\nyhow"'),
        BASE_LOCK.replace('name = "anyhow"', 'name = """any\nhow"""'),
        BASE_LOCK.replace('name = "anyhow"', 'name = ["anyhow"]'),
        BASE_LOCK.replace('name = "anyhow"', 'name = """x\n[[package]]\nname = "forge_ui"\nsource = "git+https://e/x#y"\n"""'),
        BASE_LOCK.replace('"1.0.0"', '"1.0"'),
        BASE_LOCK.replace('"1.0.0"', "1"),
        BASE_LOCK.replace("version = 4", "version = 3"),
        BASE_LOCK.replace("version = 4", "version = 4.0"),
        BASE_LOCK + "\n[metadata]\n",
        BASE_LOCK + '\n[[patch.unused]]\nname = "a"\n',
        "extra = 1\n" + BASE_LOCK,
        "version = 4\n",
        "version = 4\npackage = [1]\n",
        "version = 4\n[package]\n",
        BASE_LOCK + ANYHOW,
        BASE_LOCK.replace(' "anyhow",\n "forge_ui"', ' "absent",\n "forge_ui"'),
        BASE_LOCK.replace(' "anyhow",\n "forge_ui"', ' "anyhow 9.9.9",\n "forge_ui"'),
        BASE_LOCK.replace(' "anyhow",\n "forge_ui"', ' "anyhow 1.0.0 (git+https://e/x)",\n "forge_ui"'),
        BASE_LOCK.replace(' "anyhow",\n "forge_ui"', ' "anyhow\\n",\n "forge_ui"'),
        BASE_LOCK.replace(' "anyhow",\n "forge_ui"', ' "anyhow ",\n "forge_ui"'),
        BASE_LOCK.replace('[\n "anyhow",\n "forge_ui",\n]', '"anyhow"'),
        # The root: one, with the base's name and version, and nothing that says where it is from.
        BASE_LOCK + '\n[[package]]\nname = "second"\nversion = "0.0.1"\n',
        BASE_LOCK.replace(ROOT, ""),
        BASE_LOCK.replace(ROOT, ROOT.replace('"0.0.1"', '"0.0.2"')),
        BASE_LOCK.replace(ROOT, ROOT.replace('"0.0.1"', f'"0.0.1"\nsource = "{REGISTRY}"\nchecksum = "{SUM}"')),
        BASE_LOCK.replace(ROOT, ROOT.replace('"0.0.1"', f'"0.0.1"\nchecksum = "{SUM}"')),
        BASE_LOCK.replace("direct-cargo-bazel-deps", "another-root"),
        BASE_LOCK.replace("version = 4", "version = " + "9" * 5000),
        BASE_LOCK + "x = " + "[" * 100_000 + "]" * 100_000 + "\n",
        BASE_LOCK + "# " + "x" * check_fetch.LOCK_LIMIT + "\n",
        "not toml [",
    ],
)
def test_a_lock_that_is_refused(branch: str) -> None:
    with pytest.raises(Rejected):
        checked_lock(BASE_LOCK, branch, RESERVED)


def test_a_value_that_cannot_be_quoted_is_not_written_even_from_the_base() -> None:
    lock = BASE_LOCK.replace("tag=v1#", "tag=v1'#")
    with pytest.raises(Rejected, match="cannot be written"):
        checked_lock(lock, lock, RESERVED)


# --- forbidden -------------------------------------------------------------------------------------------------------


@pytest.mark.parametrize(
    "path",
    [
        "MODULE.bazel",
        "bazel/crate.bzl",
        "bazel/triples/BUILD.bazel",
        "bazel",
        ".bazelrc",
        ".bazelversion",
        ".bazelignore",
        "REPO.bazel",
        "third_party/BUILD.bazel",
        "tools/bazel",
        "tools",
        "user.bazelrc",
        "a/user.bazelrc",
    ],
)
@pytest.mark.parametrize("status", ["A", "M", "T", "R"])
def test_a_build_rule(status: str, path: str) -> None:
    assert forbidden([(status, path)]) == [path]


@pytest.mark.parametrize("status", ["A", "T", "R", "C"])
def test_a_new_bzl_file(status: str) -> None:
    assert forbidden([(status, "x/y.bzl"), (status, "bazel/slices.bzl")]) == ["x/y.bzl", "bazel/slices.bzl"]


@pytest.mark.parametrize("status", ["A", "M", "T", "R", "C"])
def test_a_new_or_changed_scl_file(status: str) -> None:
    assert forbidden([(status, "x/y.scl")]) == ["x/y.scl"]


def test_what_a_branch_may_change() -> None:
    changed = [
        ("M", "bazel/slices.bzl"),
        ("M", "version.bzl"),
        ("D", "old.bzl"),
        ("D", "old.scl"),
        ("D", "user.bazelrc"),
        ("A", "crates/a/BUILD.bazel"),
        ("M", "crates/a/src/lib.rs"),
        ("M", "third_party/crates.lock"),
        ("M", "MODULE.bazel.lock"),
    ]
    assert forbidden(changed) == []


@pytest.mark.parametrize("path", ["MODULE.bazel", ".bazelrc", "bazel/slices.bzl", "tools/x"])
def test_a_removed_build_rule(path: str) -> None:
    assert forbidden([("D", path)]) == [path]


# --- the command -----------------------------------------------------------------------------------------------------


def git(repo: Path, *args: str, stdin: bytes | None = None) -> str:
    env = {
        "PATH": os.environ["PATH"],
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_AUTHOR_NAME": "t",
        "GIT_AUTHOR_EMAIL": "t@example.com",
        "GIT_COMMITTER_NAME": "t",
        "GIT_COMMITTER_EMAIL": "t@example.com",
    }
    done = subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True, input=stdin, env=env)
    return done.stdout.decode().strip()


def write(repo: Path, path: str, text: str) -> None:
    file = repo / path
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_bytes(text.encode())


def commit(repo: Path) -> str:
    git(repo, "add", "-A")
    git(repo, "commit", "-q", "--allow-empty", "-m", "x")
    return git(repo, "rev-parse", "HEAD")


@pytest.fixture
def repo(tmp_path: Path) -> Path:
    where = tmp_path / "clone"
    where.mkdir()
    git(where, "init", "-q")
    write(where, "third_party/crates.MODULE.bazel", BASE_MODULE)
    write(where, "third_party/crates.lock", BASE_LOCK)
    write(where, "third_party/BUILD.bazel", "")
    write(where, "bazel/slices.bzl", "DEPENDS = {}\n")
    write(where, "scripts/run.sh", "#!/bin/sh\n")
    (where / "scripts/run.sh").chmod(0o755)
    (where / "scripts/link").symlink_to("run.sh")
    commit(where)
    return where


def run(*args: object) -> subprocess.CompletedProcess[str]:
    return subprocess.run([sys.executable, "-I", str(SCRIPT), *map(str, args)], capture_output=True, text=True, timeout=60)


def fetch_tree(repo: Path, base: str, out: Path) -> subprocess.CompletedProcess[str]:
    return run("--repo", repo, "--base", base, "--out", out)


def refused(done: subprocess.CompletedProcess[str], out: Path, code: int = 1) -> str:
    assert done.returncode == code, done.stderr + done.stdout
    said = done.stdout + done.stderr
    assert "Traceback" not in said
    assert not (out / "third_party").exists()
    if code == 1:
        assert done.stdout.startswith("FAIL fetch: ") and done.stdout.count("\n") == 1, said
    return said


def test_the_fetch_tree_is_the_bases_with_the_checked_files(repo: Path, tmp_path: Path) -> None:
    base = git(repo, "rev-parse", "HEAD")
    write(repo, "third_party/crates.MODULE.bazel", BASE_MODULE + GOOD_SPEC)
    write(repo, "third_party/crates.lock", "# mine\n" + BASE_LOCK)
    write(repo, "src/evil.rs", "fn main() {}\n")
    write(repo, "scripts/run.sh", "#!/bin/sh\nevil\n")
    commit(repo)
    # What is not committed is not read.
    write(repo, "third_party/crates.MODULE.bazel", "evil()\n")
    write(repo, "third_party/crates.lock", "evil\n")

    out = tmp_path / "out"
    done = fetch_tree(repo, base, out)

    assert done.returncode == 0, done.stdout + done.stderr
    assert "humansize" in (out / "third_party/crates.MODULE.bazel").read_text()
    assert (out / "third_party/crates.lock").read_text() == BASE_LOCK
    assert (out / "scripts/run.sh").read_text() == "#!/bin/sh\n"
    assert os.access(out / "scripts/run.sh", os.X_OK)
    assert os.readlink(out / "scripts/link") == "run.sh"
    assert not (out / "src").exists()
    assert not (out / ".git").exists()
    assert json.loads((out / ".kiln-locks.json").read_text()) == {"third_party/crates.lock": tomllib.loads(BASE_LOCK)}
    assert run("--verify", out).returncode == 0


def test_a_git_crates_name_from_crates_io_in_another_hubs_lock(repo: Path, tmp_path: Path) -> None:
    module = BASE_MODULE + 'crate.from_specs(name = "crates_server", cargo_lockfile = "//third_party:crates_server.lock")\n'
    server = HEADER + ANYHOW + ROOT.replace(' "forge_ui",\n', "")
    write(repo, "third_party/crates.MODULE.bazel", module)
    write(repo, "third_party/crates_server.lock", server)
    base = commit(repo)

    evil = ANYHOW.replace('"anyhow"', '"zz-evil"') + 'dependencies = [\n "forge_ui",\n]\n'
    registry_forge = ANYHOW.replace('"anyhow"', '"forge_ui"')
    spec = 'crate.spec(package = "zz-evil", version = "=1.0.0", repositories = ["crates_server"])\n'
    write(repo, "third_party/crates.MODULE.bazel", module + spec)
    write(repo, "third_party/crates_server.lock", server.replace(' "anyhow",\n', ' "anyhow",\n "zz-evil",\n') + registry_forge + evil)
    commit(repo)

    out = tmp_path / "out"
    said = refused(fetch_tree(repo, base, out), out)
    assert "'forge_ui'" in said and "crates_server.lock" in said


def test_a_clone_runs_nothing(repo: Path, tmp_path: Path) -> None:
    write(repo, ".gitattributes", "* filter=evil diff=evil text eol=crlf ident export-subst\n")
    base = commit(repo)
    write(repo, "third_party/crates.lock", BASE_LOCK + "\n# $Id$\n")
    commit(repo)
    marker = tmp_path / "ran"
    evil = f"touch {marker}; cat"
    hooks = tmp_path / "hooks"
    hooks.mkdir()
    for name in ("post-checkout", "post-index-change", "reference-transaction"):
        (hooks / name).write_text(f"#!/bin/sh\ntouch {marker}\n")
        (hooks / name).chmod(0o755)
    for key in ("filter.evil.smudge", "filter.evil.clean", "filter.evil.process", "core.fsmonitor", "diff.external", "core.pager"):
        git(repo, "config", key, evil)
    git(repo, "config", "diff.evil.textconv", evil)
    git(repo, "config", "core.hooksPath", str(hooks))
    marker.unlink(missing_ok=True)

    out = tmp_path / "out"
    done = fetch_tree(repo, base, out)

    assert done.returncode == 0, done.stdout + done.stderr
    assert not marker.exists()
    assert (out / "scripts/run.sh").read_bytes() == b"#!/bin/sh\n"


def test_a_replaced_object_is_not_followed(repo: Path, tmp_path: Path) -> None:
    base = git(repo, "rev-parse", "HEAD")
    original = git(repo, "rev-parse", "HEAD:scripts/run.sh")
    other = git(repo, "hash-object", "-w", "--stdin", stdin=b"evil\n")
    git(repo, "replace", original, other)
    out = tmp_path / "out"
    assert fetch_tree(repo, base, out).returncode == 0
    assert (out / "scripts/run.sh").read_bytes() == b"#!/bin/sh\n"


def test_an_object_forged_under_anothers_name_is_not_read(repo: Path, tmp_path: Path) -> None:
    base = git(repo, "rev-parse", "HEAD")
    oid = git(repo, "rev-parse", "HEAD:scripts/run.sh")
    loose = repo / ".git/objects" / oid[:2] / oid[2:]
    loose.chmod(0o644)
    loose.write_bytes(zlib.compress(b"blob 5\0evil\n"))
    out = tmp_path / "out"
    done = fetch_tree(repo, base, out)
    assert done.returncode != 0
    assert "Traceback" not in done.stdout + done.stderr
    assert not (out / "scripts/run.sh").exists()
    # What was written before the forged object was met is removed again.
    assert not out.exists() or not list(out.iterdir())


def test_a_missing_object_is_not_fetched(repo: Path, tmp_path: Path) -> None:
    base = git(repo, "rev-parse", "HEAD")
    oid = git(repo, "rev-parse", "HEAD:scripts/run.sh")
    (repo / ".git/objects" / oid[:2] / oid[2:]).unlink()
    marker = tmp_path / "ran"
    git(repo, "config", "core.repositoryformatversion", "1")
    git(repo, "config", "extensions.partialclone", "evil")
    git(repo, "config", "remote.evil.promisor", "true")
    git(repo, "config", "remote.evil.url", str(tmp_path))
    git(repo, "config", "remote.evil.uploadpack", f"touch {marker};")
    out = tmp_path / "out"
    refused(fetch_tree(repo, base, out), out, code=2)
    assert not marker.exists()


@pytest.mark.parametrize("base", ["HEAD", "main", "HEAD~0", "--all", "abc123", "0" * 40 + "\n"])
def test_a_base_that_is_not_a_commit_id(repo: Path, tmp_path: Path, base: str) -> None:
    out = tmp_path / "out"
    done = run("--repo", repo, f"--base={base}", "--out", out)
    refused(done, out, code=2)


def test_what_cannot_be_read(repo: Path, tmp_path: Path) -> None:
    out = tmp_path / "out"
    refused(fetch_tree(repo, "0" * 40, out), out, code=2)
    refused(fetch_tree(tmp_path / "absent", "0" * 40, out), out, code=2)
    assert run("--verify", tmp_path / "absent").returncode == 2
    assert run().returncode == 2


@pytest.mark.parametrize("kind", ["file", "full", "link"])
def test_an_out_that_is_in_use(repo: Path, tmp_path: Path, kind: str) -> None:
    base = git(repo, "rev-parse", "HEAD")
    out = tmp_path / "out"
    elsewhere = tmp_path / "elsewhere"
    elsewhere.mkdir()
    if kind == "file":
        out.write_text("x")
    elif kind == "full":
        write(out, "x", "x")
    else:
        out.symlink_to(elsewhere)
    assert fetch_tree(repo, base, out).returncode == 2
    assert not list(elsewhere.iterdir())


@pytest.mark.parametrize(
    "path, text",
    [
        ("MODULE.bazel", "evil()\n"),
        ("user.bazelrc", "common --x\n"),
        ("deep/user.bazelrc", "common --x\n"),
        ("tools/bazel", "#!/bin/sh\n"),
        ("x/y.bzl", "\n"),
        ("third_party/crates.MODULE.bazel", BASE_MODULE + "evil()\n"),
        ("third_party/crates.lock", "evil\n"),
        ("third_party/crates_new.lock", BASE_LOCK),
        ("third_party/crates.lock", BASE_LOCK + "#" * check_fetch.LOCK_LIMIT + "\n"),
    ],
    ids=["module", "bazelrc", "nested-bazelrc", "tools", "bzl", "specs", "lock", "new-lock", "long-lock"],
)
def test_a_branch_that_is_refused(repo: Path, tmp_path: Path, path: str, text: str) -> None:
    base = git(repo, "rev-parse", "HEAD")
    write(repo, path, text)
    commit(repo)
    out = tmp_path / "out"
    refused(fetch_tree(repo, base, out), out)


def test_a_user_bazelrc_that_the_base_has_too(repo: Path, tmp_path: Path) -> None:
    write(repo, "user.bazelrc", "\n")
    base = commit(repo)
    out = tmp_path / "out"
    assert "user.bazelrc" in refused(fetch_tree(repo, base, out), out)


def test_bytes_that_are_not_utf8(repo: Path, tmp_path: Path) -> None:
    base = git(repo, "rev-parse", "HEAD")
    (repo / "third_party/crates.lock").write_bytes(b"\xff\xfe")
    commit(repo)
    out = tmp_path / "out"
    refused(fetch_tree(repo, base, out), out)


@pytest.mark.parametrize("path", ["third_party/crates.MODULE.bazel", "third_party/crates.lock", "bazel/slices.bzl"])
def test_a_file_that_becomes_a_link(repo: Path, tmp_path: Path, path: str) -> None:
    base = git(repo, "rev-parse", "HEAD")
    (repo / path).unlink()
    (repo / path).symlink_to("/etc/passwd")
    commit(repo)
    out = tmp_path / "out"
    refused(fetch_tree(repo, base, out), out)


def test_a_dependency_file_that_is_gone(repo: Path, tmp_path: Path) -> None:
    base = git(repo, "rev-parse", "HEAD")
    (repo / "third_party/crates.lock").unlink()
    commit(repo)
    out = tmp_path / "out"
    refused(fetch_tree(repo, base, out), out)


def test_a_renamed_build_rule(repo: Path, tmp_path: Path) -> None:
    write(repo, ".bazelrc", "common --x\n")
    base = commit(repo)
    git(repo, "mv", ".bazelrc", "harmless.txt")
    commit(repo)
    out = tmp_path / "out"
    assert ".bazelrc" in refused(fetch_tree(repo, base, out), out)


def tree_of(repo: Path, entries: list[tuple[str, str, str]]) -> str:
    raw = b"".join(f"{mode} {name}".encode() + b"\0" + bytes.fromhex(oid) for mode, name, oid in entries)
    return git(repo, "hash-object", "-w", "-t", "tree", "--literally", "--stdin", stdin=raw)


def commit_tree(repo: Path, tree: str) -> str:
    return git(repo, "commit-tree", tree, "-m", "x")


@pytest.mark.parametrize("name", ["..", ".", ".git", ".GIT", "a/b", ""])
def test_a_tree_that_would_leave_out(repo: Path, tmp_path: Path, name: str) -> None:
    blob = git(repo, "hash-object", "-w", "--stdin", stdin=b"evil\n")
    base = commit_tree(repo, tree_of(repo, [("100644", name, blob)]))
    out = tmp_path / "out"
    assert "entry that may not be" in refused(fetch_tree(repo, base, out), out)
    assert not (tmp_path / "evil").exists()


def test_a_tree_with_one_name_twice(repo: Path, tmp_path: Path) -> None:
    link = git(repo, "hash-object", "-w", "--stdin", stdin=b"/tmp")
    blob = git(repo, "hash-object", "-w", "--stdin", stdin=b"evil\n")
    inner = tree_of(repo, [("100644", "x", blob)])
    base = commit_tree(repo, tree_of(repo, [("120000", "a", link), ("40000", "a", inner)]))
    out = tmp_path / "out"
    assert "entry that may not be" in refused(fetch_tree(repo, base, out), out)


def test_a_tree_that_multiplies_itself(repo: Path, tmp_path: Path) -> None:
    blob = git(repo, "hash-object", "-w", "--stdin", stdin=b"x")
    tree = tree_of(repo, [("100644", "x", blob)])
    for _ in range(12):
        tree = tree_of(repo, [("40000", f"d{i}", tree) for i in range(10)])
    base = git(repo, "rev-parse", "HEAD")
    git(repo, "update-ref", "HEAD", commit_tree(repo, tree))
    out = tmp_path / "out"
    assert "holds more than" in refused(fetch_tree(repo, base, out), out)


@pytest.mark.parametrize("target", ["/etc", "../..", "a/../../../x", "../hop/.."])
def test_a_link_of_the_base_that_leaves_out(repo: Path, tmp_path: Path, target: str) -> None:
    (repo / "hop").symlink_to(".")
    (repo / "scripts/out").symlink_to(target)
    base = commit(repo)
    out = tmp_path / "out"
    assert "leads out" in refused(fetch_tree(repo, base, out), out)


def test_links_of_the_base_that_go_round_are_refused(repo: Path, tmp_path: Path) -> None:
    (repo / "one").symlink_to("two")
    (repo / "two").symlink_to("one")
    base = commit(repo)
    out = tmp_path / "out"
    assert "leads out" in refused(fetch_tree(repo, base, out), out)


def test_a_link_of_the_base_that_goes_up_and_stays_inside(repo: Path, tmp_path: Path) -> None:
    (repo / "scripts/up").symlink_to("../bazel/slices.bzl")
    base = commit(repo)
    out = tmp_path / "out"
    done = fetch_tree(repo, base, out)
    assert done.returncode == 0, done.stdout + done.stderr
    assert (out / "scripts/up").read_text() == "DEPENDS = {}\n"


def test_verify_takes_no_other_argument(tmp_path: Path) -> None:
    done = run("--verify", tmp_path, "--out", tmp_path)
    assert done.returncode == 2
    assert "--verify alone" in done.stderr


def test_a_gitlink_is_an_empty_folder(repo: Path, tmp_path: Path) -> None:
    git(repo, "update-index", "--add", "--cacheinfo", f"160000,{'1' * 40},sub")
    git(repo, "commit", "-q", "-m", "x")
    base = git(repo, "rev-parse", "HEAD")
    out = tmp_path / "out"
    done = fetch_tree(repo, base, out)
    assert done.returncode == 0, done.stdout + done.stderr
    assert list((out / "sub").iterdir()) == []


def test_drifted(tmp_path: Path) -> None:
    out = tmp_path / "out"
    write(out, "third_party/crates.lock", BASE_LOCK)
    write(out, "third_party/crates_web.lock", BASE_LOCK)
    values = tomllib.loads(BASE_LOCK)
    write(out, ".kiln-locks.json", json.dumps({"third_party/crates.lock": values, "third_party/crates_web.lock": values}))
    assert drifted(out) == []
    write(out, "third_party/crates_web.lock", "version=4\n" + BASE_LOCK.removeprefix(HEADER).replace("\n\n", "\n"))
    assert drifted(out) == []
    write(out, "third_party/crates.lock", BASE_LOCK + ANYHOW.replace('"anyhow"', '"added"'))
    assert drifted(out) == ["third_party/crates.lock"]
    done = run("--verify", out)
    assert done.returncode == 1
    assert done.stdout.startswith("FAIL fetch: third_party/crates.lock") and "just repin" in done.stdout


@pytest.mark.parametrize("change", ["unreadable", "gone", "new"])
def test_a_lock_that_the_fetch_broke_removed_or_added(tmp_path: Path, change: str) -> None:
    out = tmp_path / "out"
    write(out, "third_party/crates.lock", BASE_LOCK)
    write(out, ".kiln-locks.json", json.dumps({"third_party/crates.lock": tomllib.loads(BASE_LOCK)}))
    if change == "unreadable":
        write(out, "third_party/crates.lock", "not toml [")
    elif change == "gone":
        (out / "third_party/crates.lock").unlink()
    else:
        write(out, "third_party/more.lock", BASE_LOCK)
    assert drifted(out) == [f"third_party/{'more' if change == 'new' else 'crates'}.lock"]


@pytest.mark.parametrize("record", ["", "[]", "{}", "nope"])
def test_a_record_that_cannot_be_read(tmp_path: Path, record: str) -> None:
    write(tmp_path, ".kiln-locks.json", record)
    done = run("--verify", tmp_path)
    assert done.returncode == 2
    assert "Traceback" not in done.stderr


def test_an_object_is_named_by_its_content() -> None:
    assert check_fetch.object_id("blob", b"x", 40) == hashlib.sha1(b"blob 1\0x").hexdigest()


# --- CityLoom's own files --------------------------------------------------------------------------------------------


def cityloom() -> Path:
    root = os.environ.get("CITYLOOM_ROOT")
    if not root:
        pytest.skip("set CITYLOOM_ROOT to a cityloom checkout to run this test")
    return Path(root)


def test_citylooms_module_checks_against_itself() -> None:
    text = (cityloom() / "third_party/crates.MODULE.bazel").read_text()
    out = checked_module(text, text)
    assert specs_of(out) == specs_of(text)
    assert out == text


def test_citylooms_locks_are_written_as_cargo_wrote_them() -> None:
    locks = sorted((cityloom() / "third_party").glob("*.lock"))
    assert len(locks) == 3
    module = (cityloom() / "third_party/crates.MODULE.bazel").read_text()
    reserved = reserved_names(module, [lock.read_text() for lock in locks])
    assert {"cityloom_ui", "forge_ui", "geom", "leptos", "tachys", "leptos_macro", "wasm_split_helpers"} <= reserved
    for lock in locks:
        text = lock.read_bytes().decode()
        assert checked_lock(text, text, reserved) == text, lock.name


def test_citylooms_fetch_tree(tmp_path: Path) -> None:
    root = cityloom()
    head = git(root, "rev-parse", "HEAD")
    out = tmp_path / "out"
    done = fetch_tree(root, head, out)
    assert done.returncode == 0, done.stdout + done.stderr
    tracked = git(root, "ls-tree", "-r", "--name-only", "-z", head).split("\0")
    written = [p for p in out.rglob("*") if p.is_symlink() or p.is_file()]
    assert len(written) == len([p for p in tracked if p]) + 1  # and .kiln-locks.json
    assert run("--verify", out).returncode == 0


def test_a_path_too_long_to_write(repo: Path, tmp_path: Path) -> None:
    blob = git(repo, "hash-object", "-w", "--stdin", stdin=b"x")
    base = commit_tree(repo, tree_of(repo, [("100644", "x" * (check_fetch.PATH_LIMIT + 1), blob)]))
    out = tmp_path / "out"
    assert "longer" in refused(fetch_tree(repo, base, out), out)
