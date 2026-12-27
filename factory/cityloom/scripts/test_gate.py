"""Tests of gate.py, against git repositories of their own and the copy of CityLoom's `scripts/ci` in testdata."""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

import ci
import gate
from conftest import CHECKOUT


def passing_runner(cmd: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: float | None = None) -> tuple[int, str]:
    """Every command the gate runs that is not git succeeds."""
    return 0, ""


def failing_version(cmd: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: float | None = None) -> tuple[int, str]:
    return (1, "error: the version line changed\n") if cmd[0] == "scripts/check-version.sh" else (0, "")


class Repo:
    """A repository of its own, on `main`."""

    def __init__(self, root: Path) -> None:
        self.root = root
        root.mkdir()
        self.git("init", "-q", "-b", "main")
        for name, value in (("user.name", "t"), ("user.email", "t@example.invalid"), ("commit.gpgsign", "false")):
            self.git("config", name, value)

    def git(self, *args: str) -> str:
        return subprocess.run(["git", *args], cwd=self.root, check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, files: dict[str, str | None], message: str = "c") -> str:
        for name, text in files.items():
            path = self.root / name
            if text is None:
                path.unlink()
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text, encoding="utf-8")
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")


@pytest.fixture
def repo(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Repo:
    # The machine's git configuration is not the test's.
    monkeypatch.setenv("GIT_CONFIG_GLOBAL", "/dev/null")
    monkeypatch.setenv("GIT_CONFIG_NOSYSTEM", "1")
    return Repo(tmp_path / "repo")


# ---- judging ----


def test_judge_red_passes_a_new_failing_test() -> None:
    assert gate.judge_red({"old"}, {"old": "ok", "new": "failed"}, "Rust") == ([], ["new"])


@pytest.mark.parametrize(
    ("before", "red", "problem"),
    [
        (set(), {"new": "ok"}, "Rust: the new test new already passes: it does not prove the change"),
        ({"old"}, {"old": "failed"}, "Rust: the existing test old fails"),
        ({"old"}, {}, "Rust: the test old is gone"),
        (set(), {"new": "ignored"}, "Rust: the new test new is ignored or skipped"),
    ],
)
def test_judge_red_refuses(before: set[str], red: dict[str, str], problem: str) -> None:
    assert gate.judge_red(before, red, "Rust")[0] == [problem]


def test_judge_kept_passes_the_same_tests_and_more() -> None:
    assert gate.judge_kept({"a", "b"}, {"b"}, {"a": "ok", "b": "ignored", "c": "ok"}) == []


def test_judge_kept_names_the_gone_and_the_ignored() -> None:
    listed = {"a", "b", "doc x::f - item (line 3)"}
    results = {"b": "ignored", "doc x::f - item (line 9)": "ok"}
    assert gate.judge_kept(listed, set(), results) == ["Rust: the test a is gone", "Rust: the test b is ignored"]


def test_newly_ignored_is_only_what_was_listed_and_not_ignored_then() -> None:
    results = {"a": "ignored", "b": "ignored", "new": "ignored", "c": "ok"}
    assert gate.newly_ignored({"a", "b", "c"}, {"b"}, results) == ["a"]


def test_cfg_test_blocks_takes_the_guarded_items_alone() -> None:
    src = '// #[cfg(test)]\nfn a() {}\n#[cfg(test)]\nuse x;\n#[cfg(all(test, unix))]\nmod t { fn b() { "}" } }\nfn c() {}\n'
    assert gate.cfg_test_blocks(src) == ["#[cfg(test)]\nuse x;", '#[cfg(all(test, unix))]\nmod t { fn b() { "}" } }']


def test_items_for_tests_holds_inner_cfgs_and_the_attributes_above_an_item() -> None:
    src = "#![cfg(unix)]\n// #![cfg(never)]\nfn a() {}\n#[allow(dead_code)]\n#[cfg(test)]\nmod t {}\n"
    assert gate.items_for_tests(src) == ["#![cfg(unix)]", "#[allow(dead_code)]\n#[cfg(test)]\nmod t {}"]


# ---- the docs gate ----


def test_docs_passes_a_page_in_both_languages(repo: Repo) -> None:
    base = repo.commit({"README.md": "a\n"})
    repo.commit({gate.DOCS_EN + "p.md": "en\n", gate.DOCS_FR + "p.md": "fr\n"})
    report = gate.Gate(repo.root, runner=passing_runner).docs(base)
    assert report.problems == []
    assert report.pages == sorted([gate.DOCS_EN + "p.md", gate.DOCS_FR + "p.md"])


def test_docs_refuses_a_guarded_file_and_a_page_without_its_other_language(repo: Repo) -> None:
    base = repo.commit({"README.md": "a\n"})
    repo.commit({".claude/notes.md": "x\n", gate.DOCS_EN + "p.md": "en\n"})
    problems = gate.Gate(repo.root, runner=passing_runner).docs(base).problems
    assert problems == [
        ".claude/notes.md: a check or the factory's own file, which the documentation flow may not change",
        f"{gate.DOCS_EN}p.md: its fr-CA page {gate.DOCS_FR}p.md is missing",
    ]


def test_docs_refuses_what_is_not_documentation(repo: Repo) -> None:
    base = repo.commit({"README.md": "a\n"})
    repo.commit({"crates/x/src/lib.rs": "\n"})
    problems = gate.Gate(repo.root, runner=passing_runner).docs(base).problems
    assert problems == ["crates/x/src/lib.rs: not documentation, and the documentation flow changes only documentation"]


# ---- accept-scope ----


def scope(repo: Repo, files: dict[str, str | None]) -> list[str]:
    base = repo.commit({"README.md": "a\n"})
    repo.commit(files)
    return gate.Gate(repo.root, runner=passing_runner).accept_scope(base).problems


def test_accept_scope_allows_a_features_own_files(repo: Repo) -> None:
    assert scope(repo, {"crates/cityloom_editor/src/view.rs": "fn a() {}\n", "web/a.css": "a {}\n"}) == []


@pytest.mark.parametrize(
    ("path", "why"),
    [
        ("justfile", "protected: what the checks run"),
        ("deploy/x.toml", "risky: deployment"),
        ("notes.txt", "outside the folders a feature is made of"),
    ],
)
def test_accept_scope_refuses(repo: Repo, path: str, why: str) -> None:
    assert scope(repo, {path: "x\n"}) == [f"{path}: {why}"]


# ---- the verdict ----


def test_verdict_passes_with_its_proof(repo: Repo, tmp_path: Path) -> None:
    head = repo.commit({"README.md": "a\n"})
    folder, verdict = proof(tmp_path, head)
    assert gate.Gate(repo.root).verdict(verdict, folder).problems == []


def test_verdict_refuses_another_head_and_a_missing_screenshot(repo: Repo, tmp_path: Path) -> None:
    repo.commit({"README.md": "a\n"})
    folder, verdict = proof(tmp_path, "0" * 40)
    (folder / "1.png").unlink()
    problems = gate.Gate(repo.root).verdict(verdict, folder).problems
    assert any("not the full sha of the worktree's HEAD" in p for p in problems)
    assert any("`screenshot` is not a file with content" in p for p in problems)


def proof(tmp_path: Path, head: str) -> tuple[Path, Path]:
    """A scratch folder with an accept of `head`: its verdict file and each criterion's screenshot and script."""
    folder = tmp_path / "scratch"
    folder.mkdir()
    criteria = []
    for n in (1, 2, 3, 4):
        (folder / f"{n}.png").write_bytes(b"\x89PNG\r\n\x1a\nx")
        (folder / f"{n}.js").write_text("go\n", encoding="utf-8")
        criteria.append({"id": n, "did": "d", "saw": "s", "screenshot": f"{n}.png", "script": f"{n}.js"})
    verdict = folder / "verdict.json"
    verdict.write_text(json.dumps({"verdict": "accept", "head": head, "criteria": criteria, "findings": []}), encoding="utf-8")
    return folder, verdict


# ---- a resolved conflict ----

LIB = "fn a() {}\n#[cfg(test)]\nmod t {\n    #[test]\n    fn keeps() {}\n}\n"


def rebased(repo: Repo, resolution: dict[str, str | None]) -> tuple[str, str]:
    """A branch that adds `b` to src/lib.rs's tests, rebased by hand onto a main that moved, with `resolution` as the
    result; gives the new base and the old head."""
    repo.commit({"src/lib.rs": LIB, "scripts/check.sh": "check\n"})
    repo.git("checkout", "-q", "-b", "work")
    old = repo.commit({"src/lib.rs": LIB + "#[test]\nfn branch_test() {}\n"})
    repo.git("checkout", "-q", "main")
    base = repo.commit({"other.txt": "moved\n"})
    repo.git("checkout", "-q", "-B", "work", base)
    repo.commit(resolution)
    return base, old


def resolved(repo: Repo, base: str, old: str) -> list[str]:
    return gate.Gate(repo.root, runner=passing_runner).resolved(base, old).problems


def test_resolved_passes_both_sides_kept(repo: Repo) -> None:
    base, old = rebased(repo, {"src/lib.rs": LIB + "#[test]\nfn branch_test() {}\n"})
    assert resolved(repo, base, old) == []


def test_resolved_finds_a_lost_test(repo: Repo) -> None:
    base, old = rebased(repo, {"src/lib.rs": LIB})
    assert "src/lib.rs: the test branch_test is not as the branch or main left it" in resolved(repo, base, old)


def test_resolved_finds_a_changed_guard(repo: Repo) -> None:
    base, old = rebased(repo, {"src/lib.rs": LIB + "#[test]\nfn branch_test() {}\n", "scripts/check.sh": "true\n"})
    assert resolved(repo, base, old) == ["scripts/check.sh: differs from main by more than the branch's own change"]


def test_resolved_finds_a_conflict_marker(repo: Repo) -> None:
    marker = "<" * 7 + " HEAD\n"
    base, old = rebased(repo, {"src/lib.rs": LIB + "#[test]\nfn branch_test() {}\n", "notes.txt": marker})
    assert resolved(repo, base, old) == ["notes.txt: a conflict marker is left"]


def test_resolved_holds_the_version_line(repo: Repo) -> None:
    base, old = rebased(repo, {"src/lib.rs": LIB + "#[test]\nfn branch_test() {}\n"})
    problems = gate.Gate(repo.root, runner=failing_version).resolved(base, old).problems
    assert problems == [f"`scripts/check-version.sh --unchanged {base}` fails: error: the version line changed"]


# ---- where CI's rules come from ----


def cli(repo: Repo, main: Path, *args: str) -> subprocess.CompletedProcess[str]:
    """gate.py as Kiln starts it, in the branch's worktree."""
    script = Path(gate.__file__)
    command = [sys.executable, "-B", str(script), *args, "--main", str(main), "--repo", str(repo.root)]
    return subprocess.run(command, cwd=repo.root, capture_output=True, text=True)


def test_ci_comes_from_main_not_the_branch(repo: Repo, tmp_path: Path) -> None:
    main = tmp_path / "main"
    shutil.copytree(CHECKOUT, main)
    base = repo.commit({"README.md": "a\n"})
    # The branch brings rules of its own, under which its code would be documentation, and a ci_changes that says so.
    repo.commit(
        {
            "crates/x/src/lib.rs": "\n",
            "scripts/ci/ci_changes.py": "raise SystemExit('the branch ran')\n",
            "scripts/ci/spec-map.json": '{"rules": [{"paths": ["**"], "docs": true}]}\n',
        }
    )
    done = cli(repo, main, "docs", "--base", base)
    assert done.returncode == 1, done.stdout + done.stderr
    assert "problem: crates/x/src/lib.rs: not documentation" in done.stdout
    assert "the branch ran" not in done.stdout + done.stderr


def test_a_main_checkout_without_ci_changes_is_refused(repo: Repo, tmp_path: Path) -> None:
    base = repo.commit({"README.md": "a\n"})
    done = cli(repo, tmp_path / "nowhere", "docs", "--base", base)
    assert done.returncode == 2
    assert done.stdout.startswith("REFUSED docs gate: scripts/ci/ci_changes.py cannot be read from ")


def test_bind_gives_the_checkouts_rules() -> None:
    assert ci.glob("a/**", "a/b/c")
    assert ci.rule_for({"rules": [{"paths": ["*.md"], "docs": True}]}, "x.md") == {"paths": ["*.md"], "docs": True}
    assert ci.root() == CHECKOUT


@pytest.mark.parametrize("name", ["tests", "faults"])
def test_gate_has_no_tests_or_faults_step(name: str, repo: Repo, capsys: pytest.CaptureFixture[str]) -> None:
    repo.commit({"a.txt": "a"})
    args = [name, "--main", str(CHECKOUT), "--repo", str(repo.root), "--base", "HEAD", "--faults", "plan.md"]
    with pytest.raises(SystemExit) as stopped:
        gate.main(args)
    assert stopped.value.code == 2
    assert f"invalid choice: '{name}'" in capsys.readouterr().err
