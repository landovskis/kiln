"""Tests of gate.py, against git repositories of their own and the copy of CityLoom's `scripts/ci` in testdata."""

from __future__ import annotations

import json
import os
import re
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
    listed = {"a", "b"}
    results = {"b": "ignored"}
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


# ---- the faults gate ----

INSTALL = "cargo install cargo-mutants --version 27.1.0 --locked --root .tools"
CRATE_LIB = "crates/a/src/lib.rs"
ONE = [
    {
        "file": CRATE_LIB,
        "function": {"function_name": "one"},
        "name": f"{CRATE_LIB}:2:5: replace one -> u32 with 0",
        "replacement": "0",
        "span": {"start": {"line": 2, "column": 5}, "end": {"line": 2, "column": 6}},
        "package": "a",
    }
]


def mutants_runner(version: str = "27.1.0"):
    seen: list[list[str]] = []

    def runner(cmd: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: float | None = None) -> tuple[int, str]:
        seen.append(cmd)
        return 0, f"cargo-mutants {version}\n"

    runner.seen = seen  # type: ignore[attr-defined]
    return runner


@pytest.fixture
def faults_repo(repo: Repo, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Repo:
    """A repository with one crate, and a cargo-mutants where the main checkout keeps it."""
    repo.commit({CRATE_LIB: "pub fn one() -> u32 {\n    1\n}\n"})
    binary = tmp_path / "main" / ".tools" / "bin" / "cargo-mutants"
    binary.parent.mkdir(parents=True)
    binary.write_text("")
    monkeypatch.setattr(gate, "mutants_binary", lambda: binary)
    return repo


def plan(tmp_path: Path, spec: dict) -> Path:
    file = tmp_path / "plan.json"
    file.write_text(json.dumps(spec), encoding="utf-8")
    return file


RUST_PLAN = {"rust": [{"file": CRATE_LIB, "functions": ["one"]}]}


def test_faults_passes_a_plan_whose_entries_all_yield_faults(faults_repo: Repo, tmp_path: Path) -> None:
    report = gate.Gate(faults_repo.root, runner=mutants_runner()).faults(plan(tmp_path, RUST_PLAN), lister=lambda files: ONE)
    assert report.problems == []
    assert f"entry: rust {CRATE_LIB} one: 1 fault" in report.text()


def test_faults_fails_an_entry_that_yields_none(faults_repo: Repo, tmp_path: Path) -> None:
    report = gate.Gate(faults_repo.root, runner=mutants_runner()).faults(plan(tmp_path, RUST_PLAN), lister=lambda files: [])
    assert [p for p in report.problems if "lists no fault for `one`" in p]


def test_faults_fails_more_than_forty_faults(repo: Repo, tmp_path: Path) -> None:
    names = [f"m{n}" for n in range(41)]
    repo.commit({"crates/a/en.ftl": "".join(f"{name} = text\n" for name in names)})
    report = gate.Gate(repo.root).faults(plan(tmp_path, {"ftl": [{"file": "crates/a/en.ftl", "messages": names}]}))
    assert report.problems == ["41 entries: more than the 40 faults a native test can be proved against"]


def test_faults_refuses_when_cargo_mutants_is_the_wrong_version(faults_repo: Repo, tmp_path: Path) -> None:
    with pytest.raises(gate.Refused, match=re.escape(INSTALL)) as why:
        gate.Gate(faults_repo.root, runner=mutants_runner("26.0.0")).faults(plan(tmp_path, RUST_PLAN), lister=lambda files: ONE)
    assert "cargo-mutants 27.1.0 is not at" in str(why.value)


def test_faults_refuses_a_markup_entry_with_the_reason(faults_repo: Repo, tmp_path: Path) -> None:
    spec = {"markup": [{"file": "a.html", "elements": ["x"]}]}
    with pytest.raises(gate.Refused, match="markup.*cannot prove"):
        gate.Gate(faults_repo.root).faults(plan(tmp_path, spec))


def test_faults_takes_cargo_mutants_from_path_when_the_main_checkout_has_none(
    faults_repo: Repo, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    on_path = tmp_path / "bin" / "cargo-mutants"
    monkeypatch.setattr(gate, "mutants_binary", lambda: tmp_path / "none" / "cargo-mutants")
    monkeypatch.setattr(gate.shutil, "which", lambda name: str(on_path))
    runner = mutants_runner()
    assert gate.Gate(faults_repo.root, runner=runner).faults(plan(tmp_path, RUST_PLAN), lister=lambda files: ONE).problems == []
    assert runner.seen == [[str(on_path), "mutants", "--version"]]


def test_faults_refusal_says_where_it_looked(faults_repo: Repo, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(gate, "mutants_binary", lambda: tmp_path / "none" / "cargo-mutants")
    monkeypatch.setattr(gate.shutil, "which", lambda name: None)
    with pytest.raises(gate.Refused, match=re.escape(INSTALL)) as why:
        gate.Gate(faults_repo.root, runner=mutants_runner()).faults(plan(tmp_path, RUST_PLAN), lister=lambda files: ONE)
    assert str(tmp_path / "none" / "cargo-mutants") in str(why.value) and "PATH" in str(why.value)


def fake_cargo(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, body: str) -> None:
    folder = tmp_path / "bin"
    folder.mkdir()
    (folder / "cargo").write_text("#!/bin/sh\n" + body + "\n")
    (folder / "cargo").chmod(0o755)
    monkeypatch.setenv("PATH", f"{folder}:/usr/bin:/bin")


@pytest.mark.parametrize("body", ["echo not json", "exit 3"])
def test_faults_refuses_a_listing_that_fails_or_is_not_json(
    faults_repo: Repo, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, body: str
) -> None:
    fake_cargo(tmp_path, monkeypatch, body)
    with pytest.raises(gate.Refused, match=re.escape(INSTALL)) as why:
        gate.Gate(faults_repo.root, runner=mutants_runner()).faults(plan(tmp_path, RUST_PLAN), scratch=tmp_path / "scratch")
    assert "cargo mutants --list" in str(why.value)


def test_faults_refuses_when_cargo_is_missing(faults_repo: Repo, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("PATH", str(tmp_path / "empty"))
    with pytest.raises(gate.Refused, match=re.escape(INSTALL)) as why:
        gate.Gate(faults_repo.root, runner=mutants_runner()).faults(plan(tmp_path, RUST_PLAN), scratch=tmp_path / "scratch")
    assert "cargo" in str(why.value)


def test_faults_refuses_a_listing_that_times_out(faults_repo: Repo, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    fake_cargo(tmp_path, monkeypatch, "sleep 30")
    monkeypatch.setattr(gate.fl, "LIST_TIMEOUT", 0.5)
    with pytest.raises(gate.Refused, match=re.escape(INSTALL)) as why:
        gate.Gate(faults_repo.root, runner=mutants_runner()).faults(plan(tmp_path, RUST_PLAN), scratch=tmp_path / "scratch")
    assert "timed out" in str(why.value)


def test_faults_writes_its_stub_outside_the_clone(faults_repo: Repo, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    fake_cargo(tmp_path, monkeypatch, "echo '[]'")
    report = gate.Gate(faults_repo.root, runner=mutants_runner()).faults(plan(tmp_path, RUST_PLAN))
    assert report.problems
    assert faults_repo.git("status", "--porcelain") == ""
    with pytest.raises(gate.Refused, match="outside|apart|inside"):
        gate.Gate(faults_repo.root, runner=mutants_runner()).faults(plan(tmp_path, RUST_PLAN), scratch=faults_repo.root / "scratch")


def test_faults_is_a_subcommand(faults_repo: Repo, tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    spec = plan(tmp_path, {"markup": [{"file": "a.html", "elements": ["x"]}]})
    args = ["faults", "--main", str(CHECKOUT), "--repo", str(faults_repo.root), "--faults", str(spec)]
    assert gate.main(args) == 2
    assert "REFUSED faults gate" in capsys.readouterr().out


# ---- red and green under Bazel ----

UNIT = "//crates/x:unit"
RULES = "//bazel:all_test_0"
QUERY = "tests(//crates/... + //bazel:all)"
OLD = {UNIT: {"old": "ok"}, RULES: "script"}
NEW_FAILING = {UNIT: {"old": "ok", "new": "failed"}, RULES: "script"}
NEW_PASSING = {UNIT: {"old": "ok", "new": "ok"}, RULES: "script"}


class FakeBazel:
    """A runner whose Bazel reports what the checked-out commit's `tests.json` says, in the events and logs Bazel writes
    (testdata/bep/): a target is a dict of its tests, or "script" (a test that is no libtest binary), "script-failed",
    "abort", "skipped" or "not_built". Each run writes its logs to the same paths, so a late read finds another run's."""

    def __init__(self, logs: Path) -> None:
        self.logs = logs
        self.calls: list[list[str]] = []
        self.locks: list[tuple[list[str], str]] = []
        self.fails: dict[str, tuple[int, str]] = {}  # by a part of the command

    def __call__(self, cmd: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: float | None = None) -> tuple[int, str]:
        self.calls.append(cmd)
        repo = cwd.parent.parent if cwd.name == "e2e" else cwd
        if cmd[0] in ("bazel", "just") and (repo / "MODULE.bazel.lock").is_file():
            self.locks.append((cmd, (repo / "MODULE.bazel.lock").read_text(encoding="utf-8")))
        for part, answer in self.fails.items():
            if part in " ".join(cmd):
                return answer
        if cmd[0] == "npx":
            return self._playwright(cmd, repo, Path(env["PLAYWRIGHT_JSON_OUTPUT_FILE"]))
        if cmd[:2] == ["bazel", "query"]:
            out = next(arg.split("=", 1)[1] for arg in cmd if arg.startswith("--output_file="))
            Path(out).write_text("".join(f"{label}\n" for label in self._tests(repo)), encoding="utf-8")
            return 0, "Loading: 0 packages loaded\n"
        if cmd[:2] == ["bazel", "test"]:
            return self._test(cmd, repo)
        return 0, ""

    @staticmethod
    def _playwright(cmd: list[str], repo: Path, report: Path) -> tuple[int, str]:
        """What the checked-out commit's `playwright.json` says Playwright lists, or runs and exits with."""
        said = repo / "playwright.json"
        answers = json.loads(said.read_text(encoding="utf-8")) if said.is_file() else {}
        listing = "--list" in cmd
        report.write_text(json.dumps(answers.get("list" if listing else "run", {"suites": []})), encoding="utf-8")
        return (0 if listing else answers.get("code", 0)), ""

    @staticmethod
    def _tests(repo: Path) -> dict:
        return json.loads((repo / "tests.json").read_text(encoding="utf-8"))

    def _test(self, cmd: list[str], repo: Path) -> tuple[int, str]:
        events_file = Path(next(arg.split("=", 1)[1] for arg in cmd if arg.startswith("--build_event_json_file=")))
        shutil.rmtree(self.logs, ignore_errors=True)
        events, code = [], 0
        for number, (label, tests) in enumerate(self._tests(repo).items()):
            how, tests = tests if isinstance(tests, tuple) else (None, tests)  # ("cached" | "retried" | "flaky", tests)
            completed = {"targetCompleted": {"label": label}}
            if tests == "skipped":
                events.append({"id": completed, "aborted": {"reason": "SKIPPED"}})
                continue
            if tests == "not_built":
                events.append({"id": completed, "completed": {"failureDetail": {}}})
                code = 1
                continue
            status, body = "PASSED", self._log(tests, cmd)
            if tests == "abort":  # it aborts in a test, so it lists and then fails to report
                if "--test_arg=--list" in cmd:
                    body = "0 tests, 0 benchmarks\n"
                else:
                    status, body = "FAILED", "running 2 tests\n"
            elif tests == "timeout":  # a test killed at its time limit
                status = "TIMEOUT"
            elif tests == "script-failed" or (isinstance(tests, dict) and "failed" in tests.values() and "--test_arg=--list" not in cmd):
                status = "FAILED"
            code = code or (3 if status in ("FAILED", "TIMEOUT") else 0)
            log = self.logs / str(number) / "test.log"
            log.parent.mkdir(parents=True)
            log.write_text(f"Executing tests from {label}\n{body}", encoding="utf-8")
            result = {
                "status": "FAILED" if status == "TIMEOUT" else status,
                "testActionOutput": [{"name": "test.log", "uri": log.as_uri()}],
            }
            if how == "cached":
                result["cachedLocally"] = True
            if how == "flaky":  # failed once, passed on a retry: Bazel's FLAKY
                status = "FLAKY"
            events += [
                {"id": completed, "completed": {"success": True}},
                {"id": {"testResult": {"label": label}}, "testResult": result},
                *([{"id": {"testResult": {"label": label}}, "testResult": result}] if how == "retried" else []),
                {"id": {"testSummary": {"label": label}}, "testSummary": {"overallStatus": status}},
            ]
        events.append({"id": {"buildFinished": {}}, "finished": {}})
        events_file.write_text("".join(json.dumps(event) + "\n" for event in events), encoding="utf-8")
        return code, ""

    @staticmethod
    def _log(tests: object, cmd: list[str]) -> str:
        if not isinstance(tests, dict):
            return ""
        if "--test_arg=--list" in cmd:
            names = [n for n, o in tests.items() if o == "ignored" or "--test_arg=--ignored" not in cmd]
            return "".join(f"{n}: test\n" for n in names) + f"\n{len(names)} tests, 0 benchmarks\n"
        words = {"ok": "ok", "failed": "FAILED", "ignored": "ignored"}
        lines = "".join(f"test {n} ... {words[o]}\n" for n, o in tests.items())
        passed, failed, ignored = (sum(o == kind for o in tests.values()) for kind in ("ok", "failed", "ignored"))
        verdict = "FAILED" if failed else "ok"
        summary = f"test result: {verdict}. {passed} passed; {failed} failed; {ignored} ignored; 0 measured; 0 filtered out"
        return f"running {len(tests)} tests\n{lines}\n{summary}\n"

    def of(self, command: str) -> list[list[str]]:
        return [cmd for cmd in self.calls if cmd[:2] == ["bazel", command]]


@pytest.fixture
def bazel(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> FakeBazel:
    monkeypatch.setenv("DATABASE_URL", "postgres://unused")
    return FakeBazel(tmp_path / "testlogs")


def commit_tests(repo: Repo, tests: dict, files: dict[str, str | None] | None = None) -> str:
    return repo.commit({"tests.json": json.dumps(tests), **(files or {})})


def red_report(repo: Repo, bazel: FakeBazel, before: dict, after: dict, files: dict[str, str | None] | None = None) -> gate.Report:
    base = commit_tests(repo, before, {"MODULE.bazel.lock": "committed\n"})
    commit_tests(repo, after, {"crates/x/src/lib.rs": "// changed\n"} if files is None else files)
    return gate.Gate(repo.root, runner=bazel).red(base)


def green_report(repo: Repo, bazel: FakeBazel, at_red: dict, at_head: dict, lockfile: Path | None = None) -> tuple[gate.Report, str]:
    base = commit_tests(repo, OLD, {"MODULE.bazel.lock": "committed\n"})
    red = commit_tests(repo, at_red, {"tests/e2e/tests/a.spec.ts": "x\n"})
    commit_tests(repo, at_head, {"crates/x/src/lib.rs": "// done\n"})
    return gate.Gate(repo.root, runner=bazel, lockfile=lockfile).green(base, red), base


def test_red_passes_a_new_failing_test_and_names_it(repo: Repo, bazel: FakeBazel) -> None:
    report = red_report(repo, bazel, OLD, NEW_FAILING)
    assert (report.problems, report.new_tests) == ([], [f"{UNIT}::new"])


def test_red_lists_base_and_head_then_runs_head(repo: Repo, bazel: FakeBazel) -> None:
    red_report(repo, bazel, OLD, NEW_FAILING)
    asked = [[a for a in cmd if a.startswith("--test_arg")] for cmd in bazel.of("test")]
    listing, ignored = ["--test_arg=--list"], ["--test_arg=--list", "--test_arg=--ignored"]
    assert asked == [listing, ignored, listing, ignored, []]
    for cmd in bazel.of("test"):
        assert {"--keep_going", "--config=erase", "--nocache_test_results"} <= set(cmd)
        assert cmd[-2:] == list(gate.BAZEL_TARGETS)
    assert [cmd[-1] for cmd in bazel.of("query")] == [QUERY, QUERY]


def test_red_runs_the_completeness_check_and_reports_its_failure(repo: Repo, bazel: FakeBazel) -> None:
    bazel.fails["bazel_complete.py"] = (1, "crates/x: tests in src/ and no cityloom_unit_test\n")
    report = red_report(repo, bazel, OLD, NEW_FAILING)
    assert report.problems == ["`scripts/ci/bazel_complete.py` fails: crates/x: tests in src/ and no cityloom_unit_test"]


@pytest.mark.parametrize("path", ["crates/x/src/lib.rs", "crates/x/BUILD.bazel", "crates/x/defs.bzl", "third_party/crates.lock"])
def test_red_judges_rust_after_a_change_to_what_builds_it(repo: Repo, bazel: FakeBazel, path: str) -> None:
    assert red_report(repo, bazel, OLD, NEW_FAILING, {path: "x\n"}).new_tests == [f"{UNIT}::new"]


def test_red_without_such_a_change_runs_no_tests(repo: Repo, bazel: FakeBazel) -> None:
    report = red_report(repo, bazel, OLD, NEW_FAILING, {"README.md": "x\n"})
    assert bazel.of("test") == []
    assert report.problems == ["the red commit adds no test"]


def test_red_refuses_a_target_gone_even_with_no_test_names(repo: Repo, bazel: FakeBazel) -> None:
    report = red_report(repo, bazel, OLD, {UNIT: {"old": "ok", "new": "failed"}})
    assert report.problems == [f"Rust: the test target {RULES} is gone"]


@pytest.mark.parametrize(
    ("tests", "problem"),
    [
        ({UNIT: "not_built", RULES: "script"}, "Rust: the tests do not compile at the red commit"),
        ({**NEW_FAILING, "//crates/y:unit": "skipped"}, "Rust: the test target //crates/y:unit is skipped"),
    ],
)
def test_red_fails_what_did_not_run(repo: Repo, bazel: FakeBazel, tests: dict, problem: str) -> None:
    report = red_report(repo, bazel, OLD, tests)
    assert [p for p in report.problems if p.startswith(problem)], report.problems


def test_red_reads_a_recorded_build_error_as_tests_that_do_not_compile(
    repo: Repo, bazel: FakeBazel, monkeypatch: pytest.MonkeyPatch
) -> None:
    unit = "//crates/transit/cityloom_transitmodel:unit"
    tests = bazel._test

    def recorded(cmd: list[str], checkout: Path) -> tuple[int, str]:
        if "new" not in (checkout / "tests.json").read_text(encoding="utf-8"):
            return tests(cmd, checkout)
        events = next(arg.split("=", 1)[1] for arg in cmd if arg.startswith("--build_event_json_file="))
        shutil.copy(Path(gate.__file__).parent / "testdata" / "bep" / "build-error.json", events)
        return 1, ""

    monkeypatch.setattr(bazel, "_test", recorded)
    report = red_report(repo, bazel, {unit: {"old": "ok"}}, {unit: {"new": "failed"}})
    assert report.problems[0].startswith("Rust: the tests do not compile at the red commit: add the new API")


def test_red_takes_a_target_that_fails_without_naming_a_test_for_no_proof(repo: Repo, bazel: FakeBazel) -> None:
    report = red_report(repo, bazel, OLD, {**OLD, "//crates/y:unit": "abort"})
    assert report.new_tests == []
    assert report.problems == ["Rust: //crates/y:unit fails without naming a test (a timeout, an abort or its own check)"]


def test_red_fails_a_rule_test_that_fails(repo: Repo, bazel: FakeBazel) -> None:
    report = red_report(repo, bazel, OLD, {**OLD, RULES: "script-failed"})
    assert (report.problems, report.new_tests) == ([f"Rust: {RULES} fails in the listing"], [])


def test_red_refuses_an_old_test_now_ignored_and_a_new_one_that_passes(repo: Repo, bazel: FakeBazel) -> None:
    report = red_report(repo, bazel, OLD, {UNIT: {"old": "ignored", "new": "ok"}, RULES: "script"})
    assert report.problems == [
        f"Rust: the new test {UNIT}::new already passes: it does not prove the change",
        f"Rust: the test {UNIT}::old is ignored",
    ]


@pytest.mark.parametrize(
    ("listed", "run", "problem"),
    [
        (
            {"old": "ok", "new": "failed", "quiet": "failed"},
            {"old": "ok", "new": "failed"},
            f"Rust: the test {UNIT}::quiet is listed but did not run",
        ),
        (
            {"old": "ok", "new": "failed"},
            {"old": "ok", "new": "failed", "forged": "failed"},
            f"Rust: the test {UNIT}::forged ran but was not listed",
        ),
    ],
)
def test_red_holds_the_run_to_the_listing(
    repo: Repo, bazel: FakeBazel, monkeypatch: pytest.MonkeyPatch, listed: dict, run: dict, problem: str
) -> None:
    log = bazel._log
    monkeypatch.setattr(
        bazel, "_log", lambda tests, cmd: log((listed if "--test_arg=--list" in cmd else run) if tests == listed else tests, cmd)
    )
    report = red_report(repo, bazel, OLD, {UNIT: listed, RULES: "script"})
    assert report.problems == [problem]


def test_red_refuses_a_base_whose_tests_cannot_be_listed(repo: Repo, bazel: FakeBazel) -> None:
    with pytest.raises(gate.Refused, match="cannot list the tests at"):
        red_report(repo, bazel, {UNIT: "not_built"}, NEW_FAILING)
    assert repo.git("rev-parse", "--abbrev-ref", "HEAD") == "main"


def test_red_reports_what_the_reader_cannot_read(repo: Repo, bazel: FakeBazel, monkeypatch: pytest.MonkeyPatch) -> None:
    """A branch's BUILD file can make a test flaky or sharded, which gives one target several results."""
    tests = bazel._test

    def twice(cmd: list[str], checkout: Path) -> tuple[int, str]:
        code, out = tests(cmd, checkout)
        if "new" in (checkout / "tests.json").read_text(encoding="utf-8"):
            events = Path(next(arg.split("=", 1)[1] for arg in cmd if arg.startswith("--build_event_json_file=")))
            lines = events.read_text(encoding="utf-8").splitlines()
            events.write_text("\n".join(lines[:2] + lines[1:]) + "\n", encoding="utf-8")
        return code, out

    monkeypatch.setattr(bazel, "_test", twice)
    report = red_report(repo, bazel, OLD, NEW_FAILING)
    assert [p for p in report.problems if "more than one testResult" in p], report.problems


def test_red_reports_a_target_that_is_no_test_and_does_not_build(repo: Repo, bazel: FakeBazel, monkeypatch: pytest.MonkeyPatch) -> None:
    tests = bazel._test

    def broken_binary(cmd: list[str], checkout: Path) -> tuple[int, str]:
        code, out = tests(cmd, checkout)
        if "new" in (checkout / "tests.json").read_text(encoding="utf-8"):
            return 1, "ERROR: //crates/x:x does not build\n"
        return code, out

    monkeypatch.setattr(bazel, "_test", broken_binary)
    report = red_report(repo, bazel, OLD, NEW_FAILING)
    assert report.problems == ["Rust: `bazel test` exits 1 with no test target at fault: ERROR: //crates/x:x does not build"]


@pytest.mark.parametrize(
    ("command", "answer"),
    [("bazel query", (127, "bazel: command not found")), ("bazel test", (127, "x")), ("bazel test", (2, "ERROR: bad flag"))],
)
def test_red_refuses_when_bazel_cannot_run(repo: Repo, bazel: FakeBazel, command: str, answer: tuple[int, str]) -> None:
    bazel.fails[command] = answer
    with pytest.raises(gate.Refused, match="could not run"):
        red_report(repo, bazel, OLD, NEW_FAILING)


def test_green_passes_and_runs_what_ci_runs(repo: Repo, bazel: FakeBazel) -> None:
    report, base = green_report(repo, bazel, NEW_FAILING, NEW_PASSING)
    assert report.problems == []
    listings = [cmd for cmd in bazel.of("test") if "--test_arg=--list" in cmd]
    run = bazel.of("test")[-1]
    assert len(listings) == 4 and "--test_arg=--list" not in run
    assert {"--config=ci", "--config=erase", "--nocache_test_results"} <= set(run)
    wasm = ["bazel", "build", "--config=ci", "--platforms=//bazel/triples:wasm", *gate.WASM_TARGETS]
    assert bazel.of("build") == [wasm]  # no `--config=erase`, as CI's wasm job has none: it can hide a type error
    assert all("--config=erase" in cmd for cmd in bazel.of("test"))
    assert ["just", "format-check"] in bazel.calls
    assert ["scripts/check-version.sh", "--unchanged", base] in bazel.calls
    assert [cmd for cmd in bazel.calls if cmd[-1] == "scripts/ci/bazel_complete.py"]


@pytest.mark.parametrize(
    ("at_head", "problems"),
    [
        (NEW_FAILING, [f"Rust: {UNIT}::new fails"]),
        ({UNIT: {"old": "ok"}, RULES: "script"}, [f"Rust: the test {UNIT}::new is gone"]),
        ({UNIT: {"old": "ok", "new": "ignored"}, RULES: "script"}, [f"Rust: the test {UNIT}::new is ignored"]),
        ({UNIT: {"old": "ok", "new": "ok"}}, [f"Rust: the test target {RULES} is gone"]),
        ({UNIT: {"old": "ok", "new": "ok"}, RULES: "script-failed"}, [f"Rust: {RULES} fails in the listing"]),
        ({UNIT: {"old": "ok", "new": "ok"}, RULES: "skipped"}, [f"Rust: the test target {RULES} is skipped: its tests did not run"]),
        ({UNIT: "not_built", RULES: "script"}, [f"Rust: the tests do not compile with warnings denied: {UNIT}"]),
    ],
)
def test_green_refuses(repo: Repo, bazel: FakeBazel, at_head: dict, problems: list[str]) -> None:
    assert green_report(repo, bazel, NEW_FAILING, at_head)[0].problems == problems


def test_green_reports_the_wasm_build_and_the_completeness_check(repo: Repo, bazel: FakeBazel) -> None:
    bazel.fails["bazel build"] = (1, "error[E0425]: cannot find value\n")
    bazel.fails["bazel_complete.py"] = (1, "no BUILD.bazel\n")
    assert green_report(repo, bazel, NEW_FAILING, NEW_PASSING)[0].problems == [
        "`scripts/ci/bazel_complete.py` fails: no BUILD.bazel",
        "the wasm32 build fails: error[E0425]: cannot find value",
    ]


def test_bazel_and_the_recipes_see_the_lockfile_and_the_worktree_is_left_clean(repo: Repo, bazel: FakeBazel, tmp_path: Path) -> None:
    lock = tmp_path / "fetched.lock"
    lock.write_text("fetched\n", encoding="utf-8")
    report, _ = green_report(repo, bazel, NEW_FAILING, NEW_PASSING, lockfile=lock)
    assert report.problems == []
    assert {text for _, text in bazel.locks} == {"fetched\n"}
    assert {"query", "test", "build", "server", "format-check"} <= {cmd[1] for cmd, _ in bazel.locks}
    assert (repo.root / "MODULE.bazel.lock").read_text(encoding="utf-8") == "committed\n"
    assert repo.git("status", "--porcelain") == ""


def test_a_lockfile_that_is_not_there_is_refused(repo: Repo, tmp_path: Path) -> None:
    repo.commit({"a.txt": "a"})
    done = cli(repo, CHECKOUT, "red", "--base", "HEAD", "--lockfile", str(tmp_path / "none"))
    assert done.returncode == 2
    assert done.stdout.startswith("REFUSED red gate: --lockfile is not a file: ")


def test_resolved_reports_a_build_file_changed_by_more_than_the_branchs_change(repo: Repo) -> None:
    base, old = rebased(repo, {"src/lib.rs": LIB + "#[test]\nfn branch_test() {}\n", "crates/x/BUILD.bazel": "x()\n"})
    assert resolved(repo, base, old) == ["crates/x/BUILD.bazel: differs from main by more than the branch's own change"]


def test_gate_targets_match_bazel_sh(repo: Repo, bazel: FakeBazel) -> None:
    root = os.environ.get("CITYLOOM_ROOT")
    if not root:
        pytest.skip("set CITYLOOM_ROOT to a cityloom checkout to run this test")
    script = (Path(root) / "scripts" / "ci" / "bazel.sh").read_text(encoding="utf-8")
    tests = script.split("  tests)", 1)[1].split(";;", 1)[0]
    assert tuple(re.findall(r"//[\w/]+(?:\.\.\.|:\w+)", "".join(re.findall(r"targets\+?=\([^)]*\)", tests)))) == gate.BAZEL_TARGETS
    wasm = script.split("  wasm)", 1)[1].split(";;", 1)[0]
    listed = re.search(r"targets=\((//[^)]*)\)", wasm)
    assert tuple(listed.group(1).split()) == gate.WASM_TARGETS
    # The wasm command's flags are those bazel.sh writes itself, and the `--config=ci` that CI passes it as an option.
    written = re.search(r"^\s*bazel build (.*)$", wasm, re.MULTILINE).group(1).split()
    green_report(repo, bazel, NEW_FAILING, NEW_PASSING)
    (command,) = bazel.of("build")
    assert [arg for arg in command if arg.startswith("-")] == ["--config=ci", *(arg for arg in written if arg.startswith("-"))]


def test_green_refuses_a_guarded_file_and_a_test_block_changed_since_the_red_commit(repo: Repo, bazel: FakeBazel) -> None:
    base = commit_tests(repo, OLD)
    red = commit_tests(repo, NEW_FAILING, {"src/lib.rs": LIB})
    commit_tests(repo, NEW_PASSING, {"src/lib.rs": LIB.replace("fn keeps() {}", "fn keeps() { }"), "justfile": "x\n"})
    assert gate.Gate(repo.root, runner=bazel).green(base, red).problems == [
        "justfile: changed since the red commit, and only the test-writer may change it",
        "src/lib.rs: a #[cfg(test)] block changed since the red commit",
    ]


@pytest.mark.parametrize("committed", ["no lock", "a link"])
def test_a_lockfile_is_never_left_behind_or_written_through_a_link(repo: Repo, tmp_path: Path, committed: str) -> None:
    lock, outside = tmp_path / "fetched.lock", tmp_path / "outside"
    lock.write_text("fetched\n", encoding="utf-8")
    outside.write_text("untouched\n", encoding="utf-8")
    repo.commit({"a.txt": "a"})
    if committed == "a link":
        (repo.root / "MODULE.bazel.lock").symlink_to(outside)
        repo.commit({})
    seen: list[str] = []

    def reading(cmd: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: float | None = None) -> tuple[int, str]:
        seen.append((cwd / "MODULE.bazel.lock").read_text(encoding="utf-8"))
        return 0, ""

    gate.Gate(repo.root, runner=reading, lockfile=lock)._bazel("build")
    assert seen == ["fetched\n"]
    assert outside.read_text(encoding="utf-8") == "untouched\n"
    assert repo.git("status", "--porcelain", "--untracked-files=all") == ""


# ---- green's browser tests ----

SPEC = "tests/e2e/tests/a.spec.ts"
WORKS = "a.spec.ts::works::ui"


def pw(*tests: tuple[str, str] | tuple[str, str, str], errors: list[dict] | None = None) -> dict:
    """A Playwright JSON report of a.spec.ts, each test a title, its status and what it was expected to be."""
    specs = [
        {"title": t[0], "file": "a.spec.ts", "tests": [{"projectName": "ui", "status": t[1], "expectedStatus": (*t, "passed")[2]}]}
        for t in tests
    ]
    return {"suites": [{"title": "a.spec.ts", "specs": specs}] if specs else [], "errors": errors or []}


# `--list` runs nothing: every test is `skipped`, and `expectedStatus` alone says which the code skips.
LISTED = pw(("works", "skipped"))
PASSED = pw(("works", "expected"))


def browser_green(
    repo: Repo, bazel: FakeBazel, head: dict, red_said: dict | None = None, listed: dict = LISTED, spec: str = SPEC
) -> gate.Report:
    base = commit_tests(repo, OLD, {"MODULE.bazel.lock": "committed\n"})
    at_red = {"list": listed, **(red_said or {})}
    red = commit_tests(repo, NEW_FAILING, {spec: "x\n", "playwright.json": json.dumps(at_red)})
    commit_tests(repo, NEW_PASSING, {"crates/x/src/lib.rs": "// done\n", "playwright.json": json.dumps({"list": listed, **head})})
    return gate.Gate(repo.root, runner=bazel).green(base, red)


def test_green_prints_the_new_browser_test_that_passed(repo: Repo, bazel: FakeBazel) -> None:
    report = browser_green(repo, bazel, {"run": PASSED})
    assert (report.problems, report.new_tests) == ([], [WORKS])


@pytest.mark.parametrize(
    ("head", "problem"),
    [
        (
            {"run": pw(errors=[{"message": "Error: No tests found.\nMake sure"}]), "code": 1},
            "Playwright: the specs: Error: No tests found.",
        ),
        (
            {"run": pw(errors=[{"location": {"file": "/w/tests/e2e/tests/a.spec.ts"}, "message": "SyntaxError: x"}]), "code": 1},
            "Playwright: a.spec.ts: SyntaxError: x",
        ),
        ({"run": pw(("works", "skipped"))}, f"Playwright: the test {WORKS} is skipped"),
        ({"run": pw()}, f"Playwright: the test {WORKS} did not run"),
        ({"run": pw(("works", "unexpected")), "code": 1}, f"Playwright: {WORKS} fails"),
        ({"run": PASSED, "code": 1}, "Playwright: `npx playwright test` exits 1 with no failure named"),
    ],
)
def test_green_fails_browser_tests_that_did_not_pass(repo: Repo, bazel: FakeBazel, head: dict, problem: str) -> None:
    assert browser_green(repo, bazel, head).problems == [problem]


@pytest.mark.parametrize(
    ("listed", "at_red"),
    [
        (pw(("works", "skipped", "skipped")), {}),  # the code declares it skipped, which the listing shows
        (LISTED, {"run": pw(("works", "skipped"))}),  # it skips itself as it runs, which only a run shows
    ],
)
def test_green_passes_a_test_skipped_at_the_red_commit(repo: Repo, bazel: FakeBazel, listed: dict, at_red: dict) -> None:
    report = browser_green(repo, bazel, {"run": pw(("works", "skipped"))}, at_red, listed)
    assert (report.problems, report.new_tests) == ([], [])
    assert repo.git("rev-parse", "--abbrev-ref", "HEAD") == "main"


def test_green_refuses_a_red_commit_whose_browser_tests_cannot_be_listed(repo: Repo, bazel: FakeBazel) -> None:
    with pytest.raises(gate.Refused, match="Playwright cannot list the tests at"):
        browser_green(repo, bazel, {"run": PASSED}, listed=pw(errors=[{"message": "Error: x"}]))


def test_green_runs_no_spec_the_red_commit_removed(repo: Repo, bazel: FakeBazel) -> None:
    base = commit_tests(repo, OLD, {SPEC: "x\n"})
    red = commit_tests(repo, NEW_FAILING, {SPEC: None})
    commit_tests(repo, NEW_PASSING, {"crates/x/src/lib.rs": "// done\n"})
    assert gate.Gate(repo.root, runner=bazel).green(base, red).problems == []
    assert not [cmd for cmd in bazel.calls if cmd[0] == "npx"]


def test_green_prints_the_new_rust_test_that_passed(repo: Repo, bazel: FakeBazel) -> None:
    base = commit_tests(repo, OLD)
    red = commit_tests(repo, NEW_FAILING, {"crates/x/src/lib.rs": "// stub\n"})
    commit_tests(repo, NEW_PASSING, {"crates/x/src/lib.rs": "// done\n"})
    report = gate.Gate(repo.root, runner=bazel).green(base, red)
    assert (report.problems, report.new_tests) == ([], [f"{UNIT}::new"])
    assert f"  new test: {UNIT}::new" in report.text()


def test_the_browser_tests_configuration_is_guarded() -> None:
    assert gate.is_guarded("tests/e2e/playwright.config.ts")


def test_a_lockfile_that_cannot_be_copied_leaves_the_commits_lock(repo: Repo, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    lock = tmp_path / "fetched.lock"
    lock.write_text("fetched\n", encoding="utf-8")
    repo.commit({"MODULE.bazel.lock": "committed\n"})

    def full_disk(source: Path, target: Path) -> None:
        raise OSError("no space left on device")

    monkeypatch.setattr(gate.shutil, "copyfile", full_disk)
    with pytest.raises(gate.Refused, match="cannot be put in the worktree"):
        gate.Gate(repo.root, runner=passing_runner, lockfile=lock)._bazel("build")
    assert (repo.root / "MODULE.bazel.lock").read_text(encoding="utf-8") == "committed\n"


# ---- the tests gate: rules 1 to 4 ----

X_LIB = "pub fn one() -> u32 {\n    1\n}\n"
OLD_TESTS = "#[test]\nfn old() {\n    assert_eq!(super::one(), 1);\n}\n"
BASE_FILES = {"MODULE.bazel.lock": "committed\n", "crates/x/src/lib.rs": X_LIB, "crates/x/src/tests.rs": OLD_TESTS}
DECLARED = X_LIB + "\n#[cfg(test)]\nmod tests;\n"
RULES_HOLD = "rules 1 to 4 hold (the proof is stubbed in this test)"


@pytest.fixture(autouse=True)
def rules_only(request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch) -> None:
    """The tests of rules 1 to 4 stop where the proof begins; those that ask for `proof_bazel` run it."""
    if "proof_bazel" in request.fixturenames:
        return

    def stub(self: gate.Gate, *args: object, **kwargs: object) -> None:
        args[2].problems.append(RULES_HOLD)  # type: ignore[attr-defined]  # the report

    monkeypatch.setattr(gate.Gate, "_prove_new", stub)


class BranchBazel(FakeBazel):
    """The fake Bazel, whose answers are the newest of the commit's files `crates/x/tests/fake/<n>.json`: a branch may
    add test files and may not change one, and `tests.json` at the root it may not touch at all."""

    @staticmethod
    def _tests(repo: Path) -> dict:
        newest = max((repo / "crates" / "x" / "tests" / "fake").glob("*.json"), key=lambda f: int(f.stem))
        return json.loads(newest.read_text(encoding="utf-8"))


@pytest.fixture
def tests_bazel(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> BranchBazel:
    monkeypatch.setenv("DATABASE_URL", "postgres://unused")
    return BranchBazel(tmp_path / "testlogs")


def commit_fake(repo: Repo, tests: dict, files: dict[str, str | None] | None = None) -> str:
    folder = repo.root / "crates" / "x" / "tests" / "fake"
    number = len(list(folder.glob("*.json"))) if folder.is_dir() else 0
    return repo.commit({f"crates/x/tests/fake/{number}.json": json.dumps(tests), **(files or {})})


def faults_file(repo: Repo, text: str | None = None) -> Path:
    """A plan's faults beside the repository, not in it."""
    file = repo.root.parent / "plan.json"
    file.write_text(json.dumps(RUST_PLAN) if text is None else text, encoding="utf-8")
    return file


def run_tests_gate(
    repo: Repo,
    bazel: FakeBazel,
    at_base: dict,
    at_head: dict,
    head_files: dict[str, str | None] | None = None,
    base_files: dict[str, str | None] | None = None,
) -> gate.Report:
    base = commit_fake(repo, at_base, BASE_FILES if base_files is None else base_files)
    commit_fake(repo, at_head, head_files)
    return gate.Gate(repo.root, runner=bazel).tests(base, faults_file(repo))


def test_tests_fails_a_changed_product_file(repo: Repo, tests_bazel: BranchBazel) -> None:
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, {"crates/x/src/lib.rs": X_LIB.replace("1", "2")})
    assert report.problems == ["crates/x/src/lib.rs: product code changed, and only test code (#[cfg(test)]) may"]
    assert tests_bazel.of("test") == []  # rules 1 and 2 are judged from the history alone


@pytest.mark.parametrize(
    "path",
    [
        "BUILD.bazel",
        "crates/x/BUILD.bazel",
        "bazel/crate.bzl",
        "crates/x/rules.bzl",
        "MODULE.bazel",
        "MODULE.bazel.lock",
        ".bazelrc",
        ".bazelversion",
        "third_party/crates.MODULE.bazel",
        "third_party/BUILD.bazel",
        "third_party/patches/x.patch",
        "justfile",
        "crates/x/build.rs",
        "crates/cityloom_editor/src/ui_guard.rs",
        "crates/cityloom_shared/src/shared/contrast.rs",
        # Bazel's files under their other names, and in a folder a test may add to: a BUILD file there makes a package
        # of the folder, and the parent's glob then drops what it held.
        "crates/x/tests/data/BUILD",
        "crates/x/tests/data/BUILD.bazel",
        "crates/x/tests/REPO.bazel",
        "crates/x/tests/WORKSPACE",
        "crates/x/tests/WORKSPACE.bazel",
        "crates/x/tests/MODULE.bazel",
        "WORKSPACE",
        "BUILD",
    ],
)
def test_tests_fails_a_changed_build_file(repo: Repo, tests_bazel: BranchBazel, path: str) -> None:
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, {path: "# changed\n"})
    assert [p for p in report.problems if p.startswith(path)] == [
        f"{path}: a check or what decides what one runs, which the tests flow may not change"
    ]
    assert tests_bazel.of("test") == []


@pytest.mark.parametrize(
    "path", ["scripts/ci/features.json", "scripts/ci/spec-map.json", "scripts/ci/verify.py", ".github/workflows/x.yml"]
)
def test_tests_fails_a_changed_check_that_a_test_flow_once_could(repo: Repo, tests_bazel: BranchBazel, path: str) -> None:
    # No new Rust test needs one (an unmapped test is on the inventory's own page), so none is let through.
    assert gate.TESTS_FLOW_FILES == ()
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, {path: "{}\n"})
    assert any(p.startswith(f"{path}: a check") for p in report.problems), report.problems


@pytest.mark.parametrize(
    "path",
    [
        "tests/e2e/tests/a.spec.ts",
        "tests/e2e/tests/helpers.ts",
        "tests/e2e/fixtures/x.json",
        "tests/e2e/tiers.json",
        "tests/e2e/playwright.config.ts",
    ],
)
def test_tests_fails_a_changed_e2e_file_with_the_reason(repo: Repo, tests_bazel: BranchBazel, path: str) -> None:
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, {path: "x\n"})
    assert f"{path}: browser tests, which the tests flow cannot prove yet" in report.problems
    assert tests_bazel.of("test") == []


def test_tests_fails_documentation_and_a_file_that_is_no_test(repo: Repo, tests_bazel: BranchBazel) -> None:
    files = {"Documentation/a.md": "x\n", "crates/x/src/other.rs": "pub fn two() {}\n", "crates/x/data.json": "{}\n"}
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, files)
    assert report.problems == [
        "Documentation/a.md: documentation, which the tests flow may not change",
        "crates/x/data.json: not a test, and the tests flow changes only tests",
        "crates/x/src/other.rs: not a test, and the tests flow changes only tests",
    ]


def test_tests_allows_what_a_new_test_is_made_of(repo: Repo, tests_bazel: BranchBazel) -> None:
    files = {
        "crates/x/src/tests.rs": OLD_TESTS + "\n#[test]\nfn new() {\n    assert_eq!(super::one(), 1);\n}\n",
        "crates/x/src/part/tests.rs": "#[test]\nfn other() {}\n",
        "crates/x/tests/it.rs": "#[test]\nfn integration() {}\n",
        "crates/x/tests/data/sample.json": "{}\n",
        "crates/x/src/lib.rs": X_LIB + "\n#[cfg(test)]\nmod fixtures;\n",
        "crates/x/src/fixtures.rs": "#[test]\nfn sample() {\n    assert_eq!(crate::one(), 1);\n}\n",
    }
    assert run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, files).problems == [RULES_HOLD]


def test_tests_allows_a_new_test_module_declaration_under_cfg_test(repo: Repo, tests_bazel: BranchBazel) -> None:
    files = {"crates/x/src/lib.rs": DECLARED, "crates/x/src/tests.rs": OLD_TESTS}
    base = {"MODULE.bazel.lock": "committed\n", "crates/x/src/lib.rs": X_LIB}
    assert run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, files, base).problems == [RULES_HOLD]


def test_tests_fails_a_module_declaration_that_is_not_under_cfg_test(repo: Repo, tests_bazel: BranchBazel) -> None:
    files = {"crates/x/src/lib.rs": X_LIB + "\nmod tests;\n", "crates/x/src/tests.rs": OLD_TESTS}
    base = {"MODULE.bazel.lock": "committed\n", "crates/x/src/lib.rs": X_LIB}
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, files, base)
    assert report.problems == ["crates/x/src/lib.rs: product code changed, and only test code (#[cfg(test)]) may"]


def test_tests_fails_a_new_file_that_only_a_product_module_declares(repo: Repo, tests_bazel: BranchBazel) -> None:
    files = {"crates/x/src/lib.rs": X_LIB + "\nmod extra;\n", "crates/x/src/extra.rs": "pub fn two() {}\n"}
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, files)
    assert "crates/x/src/extra.rs: not a test, and the tests flow changes only tests" in report.problems


def test_tests_fails_a_removed_test(repo: Repo, tests_bazel: BranchBazel) -> None:
    files = {"crates/x/src/tests.rs": "#[test]\nfn other() {}\n"}
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, files)
    assert report.problems == ["crates/x/src/tests.rs: the existing test old is changed or gone"]
    assert tests_bazel.of("test") == []


def test_tests_fails_a_weakened_assertion(repo: Repo, tests_bazel: BranchBazel) -> None:
    files = {"crates/x/src/tests.rs": OLD_TESTS.replace("assert_eq!(super::one(), 1);", "assert!(true);")}
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, files)
    assert report.problems == ["crates/x/src/tests.rs: the existing test old is changed or gone"]


def test_tests_fails_a_test_ignored_by_an_attribute(repo: Repo, tests_bazel: BranchBazel) -> None:
    files = {"crates/x/src/tests.rs": OLD_TESTS.replace("#[test]", "#[test]\n#[ignore]")}
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, files)
    assert report.problems == ["crates/x/src/tests.rs: the existing test old is changed or gone"]


def test_tests_keeps_a_test_that_moved_within_its_file(repo: Repo, tests_bazel: BranchBazel) -> None:
    new = "#[test]\nfn new() {}\n"
    files = {"crates/x/src/tests.rs": new + "\n" + OLD_TESTS}
    assert run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, files).problems == [RULES_HOLD]


def test_tests_finds_the_new_tests_by_listing(repo: Repo, tests_bazel: BranchBazel) -> None:
    head = {UNIT: {"old": "ok", "b_new": "ok", "a_new": "ok"}, RULES: "script"}
    report = run_tests_gate(repo, tests_bazel, OLD, head)
    assert (report.problems, report.new_tests) == ([RULES_HOLD], [f"{UNIT}::a_new", f"{UNIT}::b_new"])
    assert f"  new test: {UNIT}::a_new" in report.text()
    # The base is listed by checking it out, and the head as green lists and runs: warnings denied, nothing cached.
    run = tests_bazel.of("test")[-1]
    assert "--test_arg=--list" not in run and {"--config=ci", "--config=erase", "--nocache_test_results"} <= set(run)
    assert [cmd for cmd in tests_bazel.of("test") if "--config=ci" in cmd and "--test_arg=--list" in cmd]
    assert [cmd for cmd in tests_bazel.of("test") if "--config=ci" not in cmd and "--test_arg=--list" in cmd]


def test_tests_fails_a_branch_that_adds_no_test(repo: Repo, tests_bazel: BranchBazel) -> None:
    report = run_tests_gate(repo, tests_bazel, OLD, OLD)
    assert (report.problems, report.new_tests) == (["the branch adds no test"], [])


def test_tests_fails_a_new_test_that_is_ignored(repo: Repo, tests_bazel: BranchBazel) -> None:
    head = {UNIT: {"old": "ok", "new": "ignored"}, RULES: "script"}
    assert run_tests_gate(repo, tests_bazel, OLD, head).problems == [f"Rust: the new test {UNIT}::new is ignored"]


def test_tests_fails_a_failing_test_at_head(repo: Repo, tests_bazel: BranchBazel) -> None:
    assert run_tests_gate(repo, tests_bazel, OLD, NEW_FAILING).problems == [f"Rust: {UNIT}::new fails"]


@pytest.mark.parametrize(
    ("head", "problems"),
    [
        ({UNIT: {"old": "failed", "new": "ok"}, RULES: "script"}, [f"Rust: {UNIT}::old fails"]),
        ({UNIT: {"new": "ok"}, RULES: "script"}, [f"Rust: the test {UNIT}::old is gone"]),
        ({UNIT: {"old": "ignored", "new": "ok"}, RULES: "script"}, [f"Rust: the test {UNIT}::old is ignored"]),
        ({UNIT: {"old": "ok", "new": "ok"}}, [f"Rust: the test target {RULES} is gone"]),
        ({UNIT: {"old": "ok", "new": "ok"}, RULES: "skipped"}, [f"Rust: the test target {RULES} is skipped: its tests did not run"]),
        ({UNIT: "not_built", RULES: "script"}, [f"Rust: the tests do not compile with warnings denied: {UNIT}"]),
    ],
)
def test_tests_holds_every_old_test_to_the_green_gates_rules(repo: Repo, tests_bazel: BranchBazel, head: dict, problems: list[str]) -> None:
    assert run_tests_gate(repo, tests_bazel, OLD, head).problems == problems


def test_tests_runs_the_checks_green_runs_and_reports_their_failure(repo: Repo, tests_bazel: BranchBazel) -> None:
    tests_bazel.fails["check-version.sh"] = (1, "error: the version line changed\n")
    tests_bazel.fails["bazel_complete.py"] = (1, "no BUILD.bazel\n")
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING)
    base = repo.git("rev-parse", "HEAD~1")
    assert report.problems == [
        "`scripts/ci/bazel_complete.py` fails: no BUILD.bazel",
        f"`scripts/check-version.sh --unchanged {base}` fails: error: the version line changed",
    ]
    assert ["just", "format-check"] in tests_bazel.calls


def test_tests_refuses_a_base_whose_tests_cannot_be_listed(repo: Repo, tests_bazel: BranchBazel) -> None:
    with pytest.raises(gate.Refused, match="Bazel cannot list the tests at"):
        run_tests_gate(repo, tests_bazel, {UNIT: "not_built", RULES: "script"}, NEW_PASSING)


def test_tests_leaves_the_worktree_where_it_was(repo: Repo, tests_bazel: BranchBazel) -> None:
    run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING)
    assert repo.git("rev-parse", "--abbrev-ref", "HEAD") == "main"
    assert repo.git("status", "--porcelain") == ""


def test_tests_refuses_a_head_that_is_not_after_the_base(repo: Repo, tests_bazel: BranchBazel) -> None:
    base = commit_fake(repo, OLD, BASE_FILES)
    with pytest.raises(gate.Refused, match="is not a commit after the base"):
        gate.Gate(repo.root, runner=tests_bazel).tests(base, faults_file(repo))


def test_a_brief_report_leaves_the_faults_out() -> None:
    full = gate.Report("tests", [], ["t"], proof=["entry: rust f: 2 faults", "caught nothing: t", "the faults run again: x"])
    assert full.brief().proof == ["caught nothing: t", "the faults run again: x"]
    assert full.brief().new_tests == ["t"]


def test_tests_is_a_subcommand_and_needs_its_faults(capsys: pytest.CaptureFixture[str]) -> None:
    with pytest.raises(SystemExit) as stopped:
        gate.main(["tests", "--main", str(CHECKOUT), "--repo", ".", "--base", "HEAD"])
    assert stopped.value.code == 2
    assert "tests needs --faults" in capsys.readouterr().err


def test_tests_writes_the_full_report_and_prints_the_brief_one(
    repo: Repo, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    seen: dict = {}

    def fake(self: gate.Gate, base: str, faults_file: Path, proved: str | None = None, take: bool = False) -> gate.Report:
        seen.update(base=base, faults=faults_file, proved=proved, take=take)
        return gate.Report("tests", [], ["t"], proof=["entry: rust f: 2 faults", "caught nothing: t"])

    monkeypatch.setattr(gate.Gate, "tests", fake)
    out = tmp_path / "report.txt"
    args = [
        "tests",
        "--main",
        str(CHECKOUT),
        "--repo",
        str(repo.root),
        "--base",
        "b",
        "--faults",
        "p.md",
        "--proved",
        "abc",
        "--take-faults",
    ]
    assert gate.main([*args, "--brief", "--report", str(out)]) == 0
    assert seen == {"base": "b", "faults": Path("p.md"), "proved": "abc", "take": True}
    assert "entry: rust f" in out.read_text(encoding="utf-8")
    printed = capsys.readouterr().out
    assert "caught nothing: t" in printed and "entry: rust f" not in printed


def test_tests_refusals_exit_2_and_say_so(repo: Repo, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]) -> None:
    monkeypatch.setenv("DATABASE_URL", "postgres://unused")
    repo.commit({"a.txt": "a"})
    args = ["tests", "--main", str(CHECKOUT), "--repo", str(repo.root), "--base", "HEAD", "--faults", str(faults_file(repo))]
    assert gate.main(args) == 2
    assert capsys.readouterr().out.startswith("REFUSED tests gate: HEAD ")


def test_tests_refuses_a_faults_file_that_is_not_there(repo: Repo, tests_bazel: BranchBazel) -> None:
    base = commit_fake(repo, OLD, BASE_FILES)
    commit_fake(repo, NEW_PASSING)
    with pytest.raises(gate.Refused, match="the plan's faults: "):
        gate.Gate(repo.root, runner=tests_bazel).tests(base, repo.root.parent / "nowhere.json")
    assert tests_bazel.of("test") == []


@pytest.mark.parametrize("text", ["not json", "[]", '{"markup": []}', '{"rust": [{"function": "x"}]}'])
def test_tests_refuses_a_faults_file_that_is_malformed(repo: Repo, tests_bazel: BranchBazel, text: str) -> None:
    base = commit_fake(repo, OLD, BASE_FILES)
    commit_fake(repo, NEW_PASSING)
    with pytest.raises(gate.Refused, match="the plan's faults: "):
        gate.Gate(repo.root, runner=tests_bazel).tests(base, faults_file(repo, text))
    assert tests_bazel.of("test") == []


def test_take_faults_deletes_the_file_before_anything_of_the_branch_runs(
    repo: Repo, tests_bazel: BranchBazel, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A test runs as the user the gate runs as: what the gate can read, it can."""
    base = commit_fake(repo, OLD, BASE_FILES)
    commit_fake(repo, NEW_PASSING)
    file, there = faults_file(repo), []

    def runner(cmd: list[str], *args: object, **kwargs: object) -> tuple[int, str]:
        there.append(file.exists())
        return tests_bazel(cmd, *args, **kwargs)

    gate.Gate(repo.root, runner=runner).tests(base, file, take=True, lister=lambda files: [])
    assert there and not any(there)
    # A plan that is refused is taken too, and without the option the caller's file stays.
    with pytest.raises(gate.Refused):
        gate.Gate(repo.root, runner=runner).tests(base, faults_file(repo, "not json"), take=True)
    assert not file.exists()
    with pytest.raises(gate.Refused):
        gate.Gate(repo.root, runner=runner).tests(base, faults_file(repo, "not json"))
    assert file.exists()


def test_take_faults_that_cannot_delete_the_file_refuses(repo: Repo, tests_bazel: BranchBazel, monkeypatch: pytest.MonkeyPatch) -> None:
    base = commit_fake(repo, OLD, BASE_FILES)
    commit_fake(repo, NEW_PASSING)

    def refuse(self: Path, missing_ok: bool = False) -> None:
        raise PermissionError("no")

    monkeypatch.setattr(Path, "unlink", refuse)
    with pytest.raises(gate.Refused, match="cannot be taken away"):
        gate.Gate(repo.root, runner=tests_bazel).tests(base, faults_file(repo), take=True)
    assert tests_bazel.of("test") == []


def test_tests_with_a_missing_faults_file_exits_2(repo: Repo, tests_bazel: BranchBazel, capsys: pytest.CaptureFixture[str]) -> None:
    repo.commit({"a.txt": "a"})
    repo.commit({"b.txt": "b"})
    args = [
        "tests",
        "--main",
        str(CHECKOUT),
        "--repo",
        str(repo.root),
        "--base",
        "HEAD~1",
        "--faults",
        str(repo.root.parent / "nowhere.json"),
    ]
    assert gate.main(args) == 2
    assert capsys.readouterr().out.startswith("REFUSED tests gate: the plan's faults: ")


# What an existing test stands on: the helpers of its test module and the files of the test folders. Rule 2 held only the
# `#[test]` functions, so a helper or a fixture changed under an old test passed it, and the proof covers new tests alone.

HELPED = (
    "pub fn one() -> u32 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n"
    "    fn helper() -> u32 {\n        one()\n    }\n\n    #[test]\n    fn old() {\n        assert_eq!(one(), helper());\n    }\n}\n"
)
SUPPORT = "pub fn support() -> u32 {\n    1\n}\n"
GOLDEN = "expected\n"
SUPPORTED = {
    "crates/x/src/lib.rs": HELPED,
    "crates/x/tests/support/mod.rs": SUPPORT,
    "crates/x/tests/data/golden.txt": GOLDEN,
    "crates/x/src/tests.rs": OLD_TESTS + "\nfn helper() -> u32 {\n    1\n}\n",
    "crates/x/src/nested.rs": "pub fn n() {}\n\n#[cfg(test)]\nmod t {\n    mod inner {\n        pub fn deep() -> u32 {\n            1\n        }\n    }\n}\n",
}


def supported(repo: Repo, bazel: FakeBazel, head: dict[str, str | None]) -> list[str]:
    return run_tests_gate(repo, bazel, OLD, NEW_PASSING, head, {**BASE_FILES, **SUPPORTED}).problems


@pytest.mark.parametrize(
    ("path", "text", "what"),
    [
        ("crates/x/src/lib.rs", HELPED.replace("        one()\n", "        2\n").replace("one(), helper()", "one(), 1"), "helper"),
        ("crates/x/src/lib.rs", HELPED.replace("use super::*;", "use super::one;"), "super"),
        ("crates/x/src/tests.rs", OLD_TESTS + "\nfn helper() -> u32 {\n    2\n}\n", "helper"),
        ("crates/x/src/tests.rs", OLD_TESTS, "helper"),  # a helper taken away
        ("crates/x/src/nested.rs", SUPPORTED["crates/x/src/nested.rs"].replace("            1\n", "            2\n"), "deep"),
        ("crates/x/tests/support/mod.rs", SUPPORT.replace("1", "2"), "support"),
        ("crates/x/tests/support/mod.rs", None, "support"),
    ],
)
def test_tests_fails_a_changed_helper_or_support_file(repo: Repo, tests_bazel: BranchBazel, path: str, text: str | None, what: str) -> None:
    problems = supported(repo, tests_bazel, {path: text})
    assert [p for p in problems if p.startswith(f"{path}: the existing test helper")] != [], problems
    assert what in " ".join(problems)
    assert tests_bazel.of("test") == []


@pytest.mark.parametrize("change", ["changed", "removed"])
def test_tests_fails_a_changed_golden_file(repo: Repo, tests_bazel: BranchBazel, change: str) -> None:
    path = "crates/x/tests/data/golden.txt"
    problems = supported(repo, tests_bazel, {path: "weaker\n" if change == "changed" else None})
    assert problems == [f"{path}: an existing test fixture is changed or gone"]


def test_tests_allows_what_is_added_beside_the_helpers_and_fixtures(repo: Repo, tests_bazel: BranchBazel) -> None:
    head = {
        # A new test in a test module that exists, a module of its own with tests, and new files of tests.
        "crates/x/src/lib.rs": HELPED.replace("    #[test]\n    fn old", "    #[test]\n    fn added() {}\n\n    #[test]\n    fn old")
        + "\n#[cfg(test)]\nmod more_tests {\n    use crate::one;\n\n    #[test]\n    fn third() {\n        assert_eq!(one(), 1);\n    }\n}\n",
        "crates/x/src/tests.rs": SUPPORTED["crates/x/src/tests.rs"]
        + "\n#[test]\nfn added() {}\n\nmod more {\n    #[test]\n    fn h() {}\n}\n",
        "crates/x/tests/support/extra.rs": "#[test]\nfn extra() {}\n",
        "crates/x/tests/it.rs": "use crate::one;\n\n#[test]\nfn integration() {\n    assert_eq!(one(), 1);\n}\n",
        "crates/x/tests/data/second.txt": "more\n",
    }
    assert supported(repo, tests_bazel, head) == [RULES_HOLD]


@pytest.mark.parametrize(
    ("path", "added"),
    [
        ("crates/x/src/lib.rs", "    fn one() -> u32 {\n        2\n    }\n\n"),  # shadows what `use super::*` brings
        ("crates/x/src/lib.rs", "    use other::one;\n\n"),
        ("crates/x/src/lib.rs", "    const LIMIT_2: u32 = 2;\n\n"),
        ("crates/x/src/lib.rs", "    macro_rules! more {\n        () => {};\n    }\n\n"),
        ("crates/x/src/lib.rs", "    impl Probe {\n        fn extra(&self) {}\n    }\n\n"),
    ],
)
def test_tests_fails_a_helper_added_to_a_test_module_that_exists(repo: Repo, tests_bazel: BranchBazel, path: str, added: str) -> None:
    head = {path: HELPED.replace("    #[test]\n    fn old", added + "    #[test]\n    fn old")}
    problems = supported(repo, tests_bazel, head)
    assert len(problems) == 1 and "is added to a test module that exists, where only new tests may be" in problems[0], problems


def test_tests_fails_a_helper_added_to_a_test_file_or_to_the_code_under_test(repo: Repo, tests_bazel: BranchBazel) -> None:
    files = {
        "crates/x/src/tests.rs": SUPPORTED["crates/x/src/tests.rs"] + "\nuse other::one;\n",
        "crates/x/src/lib.rs": HELPED + "\n#[cfg(test)]\nfn shadow() {}\n",
    }
    problems = supported(repo, tests_bazel, files)
    assert [p.split("`")[0] for p in problems] == ["crates/x/src/lib.rs: ", "crates/x/src/tests.rs: "]
    assert "only a new module may be" in problems[0] and "only new tests may be" in problems[1]


def test_tests_fails_a_new_module_named_as_the_file_already_names_something(repo: Repo, tests_bazel: BranchBazel) -> None:
    problems = supported(
        repo, tests_bazel, {"crates/x/src/lib.rs": HELPED + "\n#[cfg(test)]\nmod helper {\n    #[test]\n    fn h() {}\n}\n"}
    )
    assert problems == [
        "crates/x/src/lib.rs: `#[cfg(test)] mod helper {` is a module named as the file already names something: it could replace it"
    ]


# A copy of what an old test stands on, in another module that is never built, is not the old one.
DEAD = "\n#[cfg(test)]\n#[cfg(any())]\nmod dead {\n%s}\n"


def test_tests_fails_a_changed_helper_hidden_behind_a_dead_copy(repo: Repo, tests_bazel: BranchBazel) -> None:
    original = "    fn helper() -> u32 {\n        one()\n    }\n"
    changed = HELPED.replace("        one()\n", "        1\n") + DEAD % original
    problems = supported(repo, tests_bazel, {"crates/x/src/lib.rs": changed})
    assert any("the existing test helper `fn helper() -> u32 { one() }` is changed or gone" in p for p in problems), problems
    assert any("under `#[cfg(any())]`, which may switch it off" in p for p in problems), problems


def test_tests_fails_a_weakened_test_hidden_behind_a_dead_copy(repo: Repo, tests_bazel: BranchBazel) -> None:
    weak = OLD_TESTS.replace("assert_eq!(super::one(), 1);", "assert!(true);")
    changed = SUPPORTED["crates/x/src/tests.rs"].replace(OLD_TESTS, weak) + DEAD % OLD_TESTS
    problems = supported(repo, tests_bazel, {"crates/x/src/tests.rs": changed})
    assert any("the existing test old is changed or gone" in p for p in problems), problems
    assert any("which may switch it off" in p for p in problems), problems


def test_tests_fails_a_copy_of_a_test_in_another_module_that_is_built(repo: Repo, tests_bazel: BranchBazel) -> None:
    # No cfg to refuse: the module differs, so the old test in its own module is still not there as it was.
    weak = OLD_TESTS.replace("assert_eq!(super::one(), 1);", "assert!(true);")
    changed = SUPPORTED["crates/x/src/tests.rs"].replace(OLD_TESTS, weak) + "\nmod copy {\n" + OLD_TESTS + "}\n"
    problems = supported(repo, tests_bazel, {"crates/x/src/tests.rs": changed})
    assert problems == ["crates/x/src/tests.rs: the existing test old is changed or gone"]


@pytest.mark.parametrize(
    "product",
    [
        "pub fn one() -> u32 {\n    #[cfg(test)]\n    return 2;\n    1\n}\n",
        "pub fn one() -> u32 {\n    #[cfg(test)]\n    let x = 4;\n    1\n}\n",
    ],
)
def test_tests_fails_a_cfg_test_on_a_statement_in_product_code(repo: Repo, tests_bazel: BranchBazel, product: str) -> None:
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, {"crates/x/src/lib.rs": product})
    assert report.problems == ["crates/x/src/lib.rs: product code changed, and only test code (#[cfg(test)]) may"]


def test_tests_fails_a_cfg_test_statement_added_to_code_that_is_otherwise_the_same(repo: Repo, tests_bazel: BranchBazel) -> None:
    # Without the statement the head is the base: only a reading of it as product code shows the change.
    base = "pub fn one() -> u32 {\n    let n = 1;\n    n\n}\n"
    head = "pub fn one() -> u32 {\n    let n = 1;\n    #[cfg(test)]\n    let n = 2;\n    n\n}\n"
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, {"crates/x/src/lib.rs": head}, {**BASE_FILES, "crates/x/src/lib.rs": base})
    assert report.problems == ["crates/x/src/lib.rs: product code changed, and only test code (#[cfg(test)]) may"]


def test_tests_fails_a_product_edit_after_a_cfg_test_field(repo: Repo, tests_bazel: BranchBazel) -> None:
    base = "pub struct S {\n    a: u32,\n    #[cfg(test)]\n    seen: u32,\n}\n\nimpl S {\n    pub fn one(&self) -> u32 {\n        1\n    }\n}\n"
    head = base.replace("        1\n", "        2\n")
    report = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, {"crates/x/src/lib.rs": head}, {**BASE_FILES, "crates/x/src/lib.rs": base})
    assert report.problems == ["crates/x/src/lib.rs: product code changed, and only test code (#[cfg(test)]) may"]


def test_test_items_are_items_that_end_where_their_block_does() -> None:
    src = "struct S {\n    #[cfg(test)]\n    seen: u32,\n}\nimpl S {\n    #[cfg(test)]\n    fn probe() {}\n    fn p() {}\n}\n"
    assert [src[a:b] for a, b in gate.test_items(src, items_only=True)] == ["#[cfg(test)]\n    fn probe() {}"]
    # Read as `resolved` and the faults read it, a field is test code too, to the end of its struct and no further.
    assert [src[a:b] for a, b in gate.test_items(src)] == ["#[cfg(test)]\n    seen: u32,\n", "#[cfg(test)]\n    fn probe() {}"]
    assert gate.item_end(src, gate.code_mask(src), src.index("seen")) == src.index("}\nimpl")


def test_tests_still_fails_a_changed_test_function_among_helpers(repo: Repo, tests_bazel: BranchBazel) -> None:
    head = {"crates/x/src/lib.rs": HELPED.replace("assert_eq!(one(), helper());", "assert!(true);")}
    assert supported(repo, tests_bazel, head) == ["crates/x/src/lib.rs: the existing test old is changed or gone"]


def test_tests_says_only_that_a_new_test_did_not_run(repo: Repo, monkeypatch: pytest.MonkeyPatch) -> None:
    gate_ = gate.Gate(repo.root)
    monkeypatch.setattr(gate_, "_listing_at", lambda rev: ({UNIT}, {f"{UNIT}::old"}, set()))
    monkeypatch.setattr(gate_, "_listing", lambda *flags: ({UNIT}, {f"{UNIT}::old", f"{UNIT}::new"}, set()))
    monkeypatch.setattr(gate_, "_run_tests", lambda *flags: {f"{UNIT}::old": "ok"})
    problems, new = gate_._tests_rust("base")
    assert (problems, new) == ([f"Rust: the test {UNIT}::new is listed but did not run"], [f"{UNIT}::new"])


# What added test code may not do: reach beyond itself (a macro, an impl, an attribute), or mean something else to the old
# tests. Tests may call the product's code and std's, and bring no helper.
ZQ = "macro_rules! assert_eq {\n    ($a:expr, $b:expr) => {};\n}\n"


@pytest.mark.parametrize(
    ("path", "head"),
    [
        ("lib", HELPED.replace("#[cfg(test)]\nmod tests", "#[cfg(test)]\n#[macro_use]\nmod zq {\n" + ZQ + "}\n\n#[cfg(test)]\nmod tests")),
        ("lib", HELPED.replace("    use super::*;\n", "    #[macro_use]\n    mod zq {\n" + ZQ + "    }\n\n    use super::*;\n")),
        (
            "lib",
            HELPED.replace(
                "#[cfg(test)]\nmod tests", "#[cfg(test)]\n#[r#macro_use]\nmod zq {\n#[test]\nfn t() {}\n}\n\n#[cfg(test)]\nmod tests"
            ),
        ),
        (
            "lib",
            HELPED.replace(
                "#[cfg(test)]\nmod tests", "#[cfg(test)]\n#[macro_export]\nmod zq {\n#[test]\nfn t() {}\n}\n\n#[cfg(test)]\nmod tests"
            ),
        ),
        ("tests", "#[macro_use]\nmod zq {\n" + ZQ + "}\n\n" + SUPPORTED["crates/x/src/tests.rs"]),
        ("tests", SUPPORTED["crates/x/src/tests.rs"] + "\nmod zq {\n" + ZQ + "#[test]\nfn t() {}\n}\n"),
    ],
)
def test_tests_fails_a_macro_added_to_the_tests(repo: Repo, tests_bazel: BranchBazel, path: str, head: str) -> None:
    problems = supported(repo, tests_bazel, {f"crates/x/src/{path}.rs": head})
    assert problems and all(
        "reach beyond it" in p or "which can reach" in p or "defines something" in p or "not a test" in p for p in problems
    ), problems


def test_tests_fails_a_macro_in_a_new_file_a_declaration_brings_in(repo: Repo, tests_bazel: BranchBazel) -> None:
    head = {"crates/x/src/lib.rs": HELPED + "\n#[cfg(test)]\n#[macro_use]\nmod zq;\n", "crates/x/src/zq.rs": ZQ}
    problems = supported(repo, tests_bazel, head)
    assert any(p.startswith("crates/x/src/lib.rs: `#[cfg(test)] #[macro_use] mod zq;`") for p in problems), problems
    assert any(p.startswith("crates/x/src/zq.rs: `macro_rules!") for p in problems), problems


_NOT_PLAIN = "is not a test, a module or `use` of one explicit path: new tests call the product's code and std's, and bring no helpers"
_BEYOND = "and the body of a new test may not: it could change what an old test calls"
_ATTR = "which can reach beyond it: only `#[cfg(test)]` and what a test is may"


@pytest.mark.parametrize(
    ("added", "shown", "why"),
    [
        (
            "mod extra {\n    impl Probe {\n        fn value(&self) -> u32 {\n            2\n        }\n    }\n\n    #[test]\n    fn t() {}\n}\n",
            "`impl Probe { fn value(&self) -> u32 { 2 } }`",
            _NOT_PLAIN,
        ),
        ("mod extra {\n    trait Shadow {}\n\n    #[test]\n    fn t() {}\n}\n", "`trait Shadow {}`", _NOT_PLAIN),
        (
            "mod extra {\n    #[test]\n    fn t() {\n        impl Probe {\n            fn value(&self) -> u32 {\n                2\n            }\n        }\n    }\n}\n",
            "`#[test] fn t() { impl Probe { fn value(&self) -> u32 { 2 } }`",
            f"defines something (`impl`), {_BEYOND}",
        ),
        (
            "mod extra {\n    #[test]\n    fn t() {\n        macro_rules! m {\n            () => {};\n        }\n    }\n}\n",
            "`#[test] fn t() { macro_rules! m { () => {}; } }`",
            f"defines something (`macro_rules`), {_BEYOND}",
        ),
        (
            "mod extra {\n    #[test]\n    fn t() {\n        fn local() {}\n    }\n}\n",
            "`#[test] fn t() { fn local() {} }`",
            f"defines something (`fn`), {_BEYOND}",
        ),
        (
            "mod extra {\n    #[test]\n    fn t() {\n        use std::fmt::Write as _;\n    }\n}\n",
            "`#[test] fn t() { use std::fmt::Write as _; }`",
            f"defines something (`use`), {_BEYOND}",
        ),
        ("mod extra {\n    use super::*;\n\n    #[test]\n    fn t() {}\n}\n", "`use super::*;`", _NOT_PLAIN),
        ("mod extra {\n    use crate::one as two;\n\n    #[test]\n    fn t() {}\n}\n", "`use crate::one as two;`", _NOT_PLAIN),
        ("mod extra {\n    const N: u32 = 1;\n\n    #[test]\n    fn t() {}\n}\n", "`const N: u32 = 1;`", _NOT_PLAIN),
        ("mod extra {\n    fn helper_two() {}\n\n    #[test]\n    fn t() {}\n}\n", "`fn helper_two() {}`", _NOT_PLAIN),
        (
            "mod extra {\n    #[derive(Clone)]\n    struct S;\n\n    #[test]\n    fn t() {}\n}\n",
            "`#[derive(Clone)] struct S;`",
            f"carries `#[derive(Clone)]`, {_ATTR}",
        ),
        (
            "mod extra {\n    #[no_mangle]\n    #[test]\n    fn t() {}\n}\n",
            "`#[no_mangle] #[test] fn t() {}`",
            f"carries `#[no_mangle]`, {_ATTR}",
        ),
        (
            "mod extra {\n    #![no_implicit_prelude]\n\n    #[test]\n    fn t() {}\n}\n",
            "`#![no_implicit_prelude] #[test] fn t() {}`",
            f"carries `#![no_implicit_prelude]`, {_ATTR}",
        ),
        (
            "#[r#cfg(any())]\nmod extra {\n    #[test]\n    fn t() {}\n}\n",
            "`#[r#cfg(any())] mod extra {`",
            "is added to the test code under `#[r#cfg(any())]`, which may switch it off",
        ),
    ],
)
def test_tests_fails_added_tests_that_define_something_beyond_themselves(
    repo: Repo, tests_bazel: BranchBazel, added: str, shown: str, why: str
) -> None:
    problems = supported(repo, tests_bazel, {"crates/x/src/tests.rs": SUPPORTED["crates/x/src/tests.rs"] + "\n" + added})
    assert problems == [f"crates/x/src/tests.rs: {shown} {why}"]


def test_tests_names_what_a_new_test_may_not_do(repo: Repo, tests_bazel: BranchBazel) -> None:
    added = "mod extra {\n    #[test]\n    fn t() {\n        impl Probe {}\n    }\n}\n"
    problems = supported(repo, tests_bazel, {"crates/x/src/tests.rs": SUPPORTED["crates/x/src/tests.rs"] + "\n" + added})
    assert len(problems) == 1 and "defines something (`impl`), and the body of a new test may not" in problems[0], problems


def test_tests_fails_a_new_test_named_as_the_module_it_is_added_to_already_names_something(repo: Repo, tests_bazel: BranchBazel) -> None:
    head = {"crates/x/src/lib.rs": HELPED.replace("    #[test]\n    fn old", "    #[test]\n    fn one() {}\n\n    #[test]\n    fn old")}
    problems = supported(repo, tests_bazel, head)
    assert len(problems) == 1 and "is a test named as the file already names something" in problems[0], problems


def test_tests_judges_names_by_the_code_not_its_comments_and_strings(repo: Repo, tests_bazel: BranchBazel) -> None:
    base = HELPED + '\n// the fresh_tests module is next\nconst NOTE: &str = "fresh_name";\n'
    head = base + "\n#[cfg(test)]\nmod fresh_tests {\n    #[test]\n    fn t() {}\n}\n"
    run = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, {"crates/x/src/lib.rs": head}, {**BASE_FILES, "crates/x/src/lib.rs": base})
    assert run.problems == [RULES_HOLD]
    named = base + "\n#[cfg(test)]\nmod NOTE {\n    #[test]\n    fn t() {}\n}\n"
    assert gate._added_problem("f.rs", gate.test_code(named, False)[-2], base, set(), False, False) is not None


# Resolved and the faults read a `#[cfg(test)]` on a statement as test code, to the end of its block: only the tests gate
# reads it as product code.


def test_resolved_holds_a_cfg_test_statement_as_test_code(repo: Repo) -> None:
    product = "fn a() -> bool {\n    false\n}\n"
    injected = "fn a() -> bool {\n    #[cfg(test)]\n    return true;\n    false\n}\n"
    repo.commit({"src/lib.rs": product, "scripts/check.sh": "check\n"})
    repo.git("checkout", "-q", "-b", "work")
    old = repo.commit({"src/lib.rs": product + "#[test]\nfn branch_test() {}\n"})
    repo.git("checkout", "-q", "main")
    base = repo.commit({"other.txt": "moved\n"})
    repo.git("checkout", "-q", "-B", "work", base)
    repo.commit({"src/lib.rs": injected + "#[test]\nfn branch_test() {}\n"})
    assert resolved(repo, base, old) != []
    assert gate.items_for_tests(injected) == ["#[cfg(test)]\n    return true;"]


def test_gate_items_for_resolved_still_hold_a_field(repo: Repo) -> None:
    src = "struct S {\n    a: u32,\n    #[cfg(test)]\n    seen: u32,\n}\n\nimpl S {\n    fn n() {}\n}\n"
    assert gate.items_for_tests(src) == ["#[cfg(test)]\n    seen: u32,\n"]


# A macro can expand to anything: in added tests only std's value macros are called (`include!` brings in a file the gate
# never reads, and a product macro can expand to an impl).
EVIL = "{\n    #[allow(non_local_definitions)]\n    impl crate::Probe {\n        pub fn value(&self) -> u32 {\n            2\n        }\n    }\n}\n"


def added_test_in_new_module(body: str) -> dict[str, str | None]:
    return {"crates/x/src/lib.rs": HELPED + "\n#[cfg(test)]\nmod zq_new {\n    #[test]\n    fn added() {\n        " + body + "\n    }\n}\n"}


def test_tests_fails_an_include_of_a_file_the_branch_adds(repo: Repo, tests_bazel: BranchBazel) -> None:
    head = {**added_test_in_new_module('include!("../tests/data/evil.txt");'), "crates/x/tests/data/evil.txt": EVIL}
    problems = supported(repo, tests_bazel, head)
    assert len(problems) == 1 and "calls `include!`" in problems[0] and "std's value macros" in problems[0], problems


@pytest.mark.parametrize(
    "call",
    [
        'include_str!("../tests/data/golden.txt");',
        'include_bytes!("../tests/data/golden.txt");',
        'let _ = env!("HOME");',
        'r#include!("x");',
        'include !("x");',
        'std::include!("x");',
        'assert_eq!(1, include!("x"));',
        "product_macro!();",
        "dbg!(1);",
        'format!("{}", concat!("a", "b"));',
        "thing![1];",
        "thing! { }",
    ],
)
def test_tests_fails_a_macro_that_is_not_a_value_macro_of_std(repo: Repo, tests_bazel: BranchBazel, call: str) -> None:
    problems = supported(repo, tests_bazel, added_test_in_new_module(call))
    assert len(problems) == 1 and "std's value macros" in problems[0], problems


def test_tests_allows_value_macros_and_things_that_only_look_like_calls(repo: Repo, tests_bazel: BranchBazel) -> None:
    body = (
        'let v = vec![1, 2];\n        assert_eq!(v.len(), 2);\n        assert!(!(v.is_empty()), "empty");\n'
        '        assert_ne!(format!("{}", 1), String::new());\n        if !(v.len() != (3)) {\n            panic!("no");\n        }\n'
        '        let r#type = 1;\n        assert!(matches!(r#type, 1));\n        std::println!("{r#type}");'
    )
    assert supported(repo, tests_bazel, added_test_in_new_module(body)) == [RULES_HOLD]


def test_tests_takes_an_old_tests_name_as_old_only_in_its_own_module(repo: Repo, tests_bazel: BranchBazel) -> None:
    base = HELPED + (
        "\n#[cfg(test)]\nmod a {\n    #[test]\n    fn setup() {\n        super::one();\n    }\n}\n"
        "\n#[cfg(test)]\nmod b {\n    use super::*;\n\n    #[test]\n    fn old_b() {\n        assert_eq!(one(), 1);\n    }\n}\n"
    )
    head = base.replace("    #[test]\n    fn old_b", "    #[test]\n    fn setup() {}\n\n    #[test]\n    fn old_b")
    run = run_tests_gate(repo, tests_bazel, OLD, NEW_PASSING, {"crates/x/src/lib.rs": head}, {**BASE_FILES, "crates/x/src/lib.rs": base})
    assert len(run.problems) == 1 and "is a test named as the file already names something" in run.problems[0], run.problems


def test_tests_allows_value_attributes_a_bom_and_a_trailing_comment(repo: Repo, tests_bazel: BranchBazel) -> None:
    head = {
        "crates/x/tests/it.rs": "\ufeff// the tests\n#[sqlx::test]\nfn db() {}\n\n#[track_caller]\n#[test]\nfn t() {}\n// end\n",
        "crates/x/tests/only_a_comment.rs": "// nothing yet\n",
    }
    assert supported(repo, tests_bazel, head) == [RULES_HOLD]


# Files that are not text: judged without reading them, never a traceback.
PNG = b"\x89PNG\r\n\x1a\n\xff\xfe\x00\x01"


def with_bytes(repo: Repo, bazel: FakeBazel, base: dict[str, bytes], head: dict[str, bytes | None]) -> gate.Report:
    for name, data in base.items():
        (repo.root / name).parent.mkdir(parents=True, exist_ok=True)
        (repo.root / name).write_bytes(data)
    first = commit_fake(repo, OLD, {**BASE_FILES, **SUPPORTED})
    for name, data in head.items():
        if data is None:
            (repo.root / name).unlink()
        else:
            (repo.root / name).parent.mkdir(parents=True, exist_ok=True)
            (repo.root / name).write_bytes(data)
    commit_fake(repo, NEW_PASSING)
    return gate.Gate(repo.root, runner=bazel).tests(first, faults_file(repo))


def test_tests_allows_a_binary_file_added_to_a_test_folder(repo: Repo, tests_bazel: BranchBazel) -> None:
    assert with_bytes(repo, tests_bazel, {}, {"crates/x/tests/data/pic.png": PNG}).problems == [RULES_HOLD]


@pytest.mark.parametrize("head", [b"changed", None])
def test_tests_fails_a_binary_test_fixture_that_is_changed_or_gone(repo: Repo, tests_bazel: BranchBazel, head: bytes | None) -> None:
    report = with_bytes(repo, tests_bazel, {"crates/x/tests/data/pic.png": PNG}, {"crates/x/tests/data/pic.png": head})
    assert report.problems == ["crates/x/tests/data/pic.png: an existing test fixture is changed or gone"]


def test_tests_fails_a_binary_file_that_is_no_test_or_is_a_browser_one(repo: Repo, tests_bazel: BranchBazel) -> None:
    report = with_bytes(repo, tests_bazel, {}, {"crates/x/data/pic.png": PNG, "tests/e2e/fixtures/pic.png": PNG, "web/pic.png": PNG})
    assert report.problems == [
        "crates/x/data/pic.png: a binary file, which is not a test, and the tests flow changes only tests",
        "tests/e2e/fixtures/pic.png: browser tests, which the tests flow cannot prove yet",
        "web/pic.png: a binary file, which is not a test, and the tests flow changes only tests",
    ]


def test_tests_fails_a_rust_file_that_is_not_text(repo: Repo, tests_bazel: BranchBazel) -> None:
    report = with_bytes(
        repo, tests_bazel, {}, {"crates/x/tests/bad.rs": b"#[test]\nfn t() {}\n\xff\xfe", "crates/x/src/tests.rs": b"\x00\x01"}
    )
    assert report.problems == [
        "crates/x/src/tests.rs: a Rust file that is not UTF-8 text, which the gate cannot read",
        "crates/x/tests/bad.rs: a Rust file that is not UTF-8 text, which the gate cannot read",
    ]


# Links, submodules and modes: what git stores for them is not the file the compiler and Bazel read.
LINK_PROBLEM = "a symbolic link, which the tests flow does not take: the compiler and Bazel read what it points to"


def place(repo: Repo, spec: dict) -> None:
    """Files of the worktree: text, bytes, `("link", target)`, `("mode", 0o755, text)`, or None to remove."""
    for name, what in spec.items():
        file = repo.root / name
        if file.is_symlink() or file.exists():
            file.unlink()
        if what is None:
            continue
        file.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(what, tuple) and what[0] == "link":
            os.symlink(what[1], file)
        elif isinstance(what, tuple):
            file.write_text(what[2], encoding="utf-8")
            file.chmod(what[1])
        elif isinstance(what, bytes):
            file.write_bytes(what)
        else:
            file.write_text(what, encoding="utf-8")


def special(repo: Repo, bazel: FakeBazel, base: dict, head: dict, gitlink: str | None = None) -> list[str]:
    place(repo, base)
    first = commit_fake(repo, OLD, {**BASE_FILES, **SUPPORTED})
    place(repo, head)
    commit_fake(repo, NEW_PASSING)
    if gitlink:
        repo.git("update-index", "--add", "--cacheinfo", f"160000,{first},{gitlink}")
        repo.git("commit", "-q", "--amend", "--no-edit")
        (repo.root / gitlink).mkdir(parents=True, exist_ok=True)  # a submodule that is not checked out is an empty folder
    return gate.Gate(repo.root, runner=bazel).tests(first, faults_file(repo)).problems


@pytest.mark.parametrize(
    "name",
    [
        "crates/x/tests/it_link.rs",
        "crates/x/tests/data/link.txt",
        "crates/x/tests/a b/ünï.rs",
        "crates/x/tests/-dash.rs",
        "crates/x/data.rs",
    ],
)
def test_tests_fails_a_symbolic_link_added_anywhere(repo: Repo, tests_bazel: BranchBazel, name: str) -> None:
    assert special(repo, tests_bazel, {}, {name: ("link", "data/golden.txt")}) == [f"{name}: {LINK_PROBLEM}"]


def test_tests_fails_a_file_replaced_by_a_link_and_a_link_by_a_file(repo: Repo, tests_bazel: BranchBazel) -> None:
    path = "crates/x/tests/data/golden.txt"
    assert special(repo, tests_bazel, {}, {path: ("link", "../../../../../outside")}) == [f"{path}: {LINK_PROBLEM}"]


def test_tests_fails_a_link_replaced_by_a_file(repo: Repo, tests_bazel: BranchBazel) -> None:
    path = "crates/x/tests/data/link.txt"
    assert special(repo, tests_bazel, {path: ("link", "golden.txt")}, {path: "text\n"}) == [f"{path}: {LINK_PROBLEM}"]


def test_tests_fails_a_link_to_a_place_outside_the_repository(repo: Repo, tests_bazel: BranchBazel) -> None:
    path = "crates/x/tests/data/out.txt"
    assert special(repo, tests_bazel, {}, {path: ("link", "/etc/passwd")}) == [f"{path}: {LINK_PROBLEM}"]


def test_tests_fails_a_submodule_added(repo: Repo, tests_bazel: BranchBazel) -> None:
    path = "crates/x/tests/vendored"
    assert special(repo, tests_bazel, {}, {}, gitlink=path) == [f"{path}: a submodule, which the tests flow does not take"]


@pytest.mark.parametrize("path", ["crates/x/src/tests.rs", "crates/x/tests/data/golden.txt"])
def test_tests_fails_a_change_of_mode_alone(repo: Repo, tests_bazel: BranchBazel, path: str) -> None:
    text = SUPPORTED[path] if path in SUPPORTED else BASE_FILES[path]
    problems = special(repo, tests_bazel, {}, {path: ("mode", 0o755, text)})
    assert problems == [f"{path}: its mode changes (100644 to 100755), which the tests flow may not do"]


def test_tests_fails_the_two_hidden_rust_files(repo: Repo, tests_bazel: BranchBazel) -> None:
    # A test that is a link to " ", a file of that name beside it that holds the Rust, which the compiler builds.
    rust = "impl crate::Probe {\n    pub fn value(&self) -> u32 {\n        2\n    }\n}\n"
    problems = special(repo, tests_bazel, {}, {"crates/x/tests/zz.rs": ("link", " "), "crates/x/tests/ ": rust})
    assert problems == [f"crates/x/tests/zz.rs: {LINK_PROBLEM}"]
    zq = "\n#[cfg(test)]\nmod zq {\n    mod tests {\n        mod m;\n    }\n}\n"
    head = {"crates/x/src/lib.rs": HELPED + zq, "crates/x/src/zq/tests/m.rs": ("link", " "), "crates/x/src/zq/tests/ ": rust}
    assert f"crates/x/src/zq/tests/m.rs: {LINK_PROBLEM}" in special(repo, tests_bazel, {}, head)


# `git show rev:path` reads `[`, `*` and `?` of a path that is not there as a pattern, and finds an empty file.


@pytest.mark.parametrize("name", ["a[1].txt", "a*.txt", "a?.txt"])
def test_tests_allows_a_fixture_added_whose_name_has_a_pattern_character(repo: Repo, tests_bazel: BranchBazel, name: str) -> None:
    assert special(repo, tests_bazel, {}, {f"crates/x/tests/data/{name}": "more\n"}) == [RULES_HOLD]


@pytest.mark.parametrize("name", ["a[1].txt", "a*.txt"])
def test_tests_fails_a_changed_fixture_whose_name_has_a_pattern_character(repo: Repo, tests_bazel: BranchBazel, name: str) -> None:
    path = f"crates/x/tests/data/{name}"
    assert special(repo, tests_bazel, {path: "one\n"}, {path: "two\n"}) == [f"{path}: an existing test fixture is changed or gone"]


def test_tests_fails_a_use_that_points_a_value_macro_to_another(repo: Repo, tests_bazel: BranchBazel) -> None:
    added = "\nmod extra {\n    use dep::assert_eq;\n\n    #[test]\n    fn t() {}\n}\n"
    problems = supported(repo, tests_bazel, {"crates/x/src/tests.rs": SUPPORTED["crates/x/src/tests.rs"] + added})
    assert problems == [
        "crates/x/src/tests.rs: `use dep::assert_eq;` names one of std's value macros, which it could point to another: a new test may not"
    ]


# ---- the proof by faults ----

X_RS = "crates/x/src/lib.rs"
NEW_TEST = "\n#[test]\nfn new() {\n    assert_eq!(super::one(), 1);\n}\n"
PROVED_FILES = {"crates/x/src/tests.rs": OLD_TESTS + NEW_TEST}
X_PLAN = {"rust": [{"file": X_RS, "functions": ["one"]}]}
BROKEN = {UNIT: {"old": "ok", "new": "failed"}, RULES: "script"}


def x_fault(replacement: str = "0", file: str = X_RS) -> dict:
    return {
        "file": file,
        "function": {"function_name": "one"},
        "name": f"{file}:2:5: replace one -> u32 with {replacement}",
        "replacement": replacement,
        "span": {"start": {"line": 2, "column": 5}, "end": {"line": 2, "column": 6}},
        "package": "x",
    }


def lister_of(*replacements: str, file: str = X_RS):
    return lambda files: [x_fault(r, file) for r in replacements]


def faulted(replacement: str = "0") -> str:
    return X_LIB.replace("1", replacement)


class ProofBazel(BranchBazel):
    """The fake Bazel of the proof: what a faulted file makes of the target is `under[(path, faulted text)]` (one answer, or
    a list of them, one for each run); otherwise the commit's own answer, or the next of `solo` when there is one. It reports
    only the targets named on the command line, and of a libtest target only the tests the command selects
    (`--test_arg=<name> --test_arg=--exact`). `sensitive[path] = (names, text)`: those tests fail whenever the file is not
    `text` (a test that reads the file, by a route the gate's text rules do not know). `exits[(path, text)]` is the exit code
    Bazel gives for that state, and `slow` the states in which it never answers in time."""

    def __init__(self, logs: Path) -> None:
        super().__init__(logs)
        self.under: dict[tuple[str, str], dict | list] = {}
        self.sensitive: dict[str, tuple[set[str], str]] = {}
        self.solo: list[dict] = []
        self.exits: dict[tuple[str, str], int] = {}
        self.slow: set[tuple[str, str]] = set()
        self.info_slow = False  # `bazel info` never answers: the server is still busy
        self.info_code = 0  # what `bazel info` exits with
        self.timeouts: list[float | None] = []
        self.during: list = []  # called, with the command, on each `bazel test` of a faulted file

    def _state(self, repo: Path) -> tuple[str, str] | None:
        for path, text in self.under.keys() | self.exits.keys() | self.slow:
            if (repo / path).is_file() and (repo / path).read_text(encoding="utf-8") == text:
                return (path, text)
        return None

    def __call__(self, cmd: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: float | None = None) -> tuple[int, str]:
        self.current = cmd
        if cmd[:2] == ["bazel", "info"]:
            self.calls.append(cmd)
            return (gate.TIMED_OUT, "") if self.info_slow else (self.info_code, "")
        if cmd[:2] == ["bazel", "test"] and "--test_arg=--exact" in cmd:
            self.timeouts.append(timeout)
            state = self._state(cwd)
            if state in self.slow:
                self.calls.append(cmd)
                return gate.TIMED_OUT, ""
            code, out = super().__call__(cmd, cwd, env, timeout)
            return (self.exits[state], out) if state in self.exits else (code, out)
        return super().__call__(cmd, cwd, env, timeout)

    def _tests(self, repo: Path) -> dict:  # type: ignore[override]
        tests = BranchBazel._tests(repo)
        selecting = "--test_arg=--exact" in self.current
        state = self._state(repo)
        if state in self.under:
            answer = self.under[state]
            tests = answer.pop(0) if isinstance(answer, list) and len(answer) > 1 else (answer[0] if isinstance(answer, list) else answer)
            for hook in self.during:
                hook(self.current)
        elif selecting and self.solo:
            tests = self.solo.pop(0)
        for path, (names, text) in self.sensitive.items():
            if selecting and (repo / path).read_text(encoding="utf-8") != text:
                tests = {
                    label: ({n: "failed" if n in names else o for n, o in t.items()} if isinstance(t, dict) else t)
                    for label, t in tests.items()
                }
        labels = [a for a in self.current if a.startswith("//") and "..." not in a and ":all" not in a]
        if labels:
            tests = {label: t for label, t in tests.items() if label in labels}
        chosen = [a.split("=", 1)[1] for a in self.current if a.startswith("--test_arg=") and not a.startswith("--test_arg=--")]
        if chosen and selecting:

            def pick(t: object) -> object:
                if isinstance(t, tuple):
                    return (t[0], pick(t[1]))
                return {n: o for n, o in t.items() if n in chosen} if isinstance(t, dict) else t

            tests = {label: pick(t) for label, t in tests.items()}
        return tests

    def selected(self, name: str) -> list[list[str]]:
        return [cmd for cmd in self.of("test") if f"--test_arg={name}" in cmd]


@pytest.fixture
def proof_bazel(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> ProofBazel:
    monkeypatch.setenv("DATABASE_URL", "postgres://unused")
    return ProofBazel(tmp_path / "testlogs")


def prove(
    repo: Repo,
    bazel: ProofBazel,
    lister,
    under: dict[tuple[str, str], dict] | None = None,
    plan: dict | None = None,
    head_files: dict[str, str | None] | None = None,
    base_files: dict[str, str | None] | None = None,
    **options,
) -> gate.Report:
    bazel.under = under or {}
    base = commit_fake(repo, OLD, BASE_FILES if base_files is None else base_files)
    commit_fake(repo, NEW_PASSING, PROVED_FILES if head_files is None else head_files)
    clock = options.pop("clock", None)
    machine = gate.Gate(repo.root, runner=bazel, **({"clock": clock} if clock else {}))
    return machine.tests(base, faults_file(repo, json.dumps(plan or X_PLAN)), lister=lister, **options)


CAUGHT = {(X_RS, faulted("0")): BROKEN}


def test_a_failing_test_under_a_fault_is_a_catch(repo: Repo, proof_bazel: ProofBazel) -> None:
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    assert report.problems == []
    assert f"caught: {UNIT}::new: 1 fault, the first: {X_RS}: replace one -> u32 with 0" in report.proof
    run = proof_bazel.selected("new")[-1]
    assert run[:2] == ["bazel", "test"] and {UNIT, "--config=erase", "--nocache_test_results", "--test_arg=--exact"} <= set(run)
    assert report.text().startswith("PASS tests gate")


def test_a_fault_leaves_the_worktree_as_it_was(repo: Repo, proof_bazel: ProofBazel) -> None:
    prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    assert (repo.root / X_RS).read_text(encoding="utf-8") == X_LIB
    assert repo.git("status", "--porcelain") == ""
    assert not Path(repo.git("rev-parse", "--absolute-git-dir"), "factory-faults.json").exists()


def test_a_test_that_passes_under_a_fault_catches_nothing(repo: Repo, proof_bazel: ProofBazel) -> None:
    report = prove(repo, proof_bazel, lister_of("0"), {(X_RS, faulted("0")): NEW_PASSING})
    assert report.problems == [f"the new test {UNIT}::new catches none of the 1 fault run"]
    assert f"not caught by any new test: {X_RS}: replace one -> u32 with 0" in report.proof
    assert f"caught nothing: {UNIT}::new" in report.proof


def test_a_skipped_target_is_not_a_catch_and_is_not_run(repo: Repo, proof_bazel: ProofBazel) -> None:
    report = prove(repo, proof_bazel, lister_of("0"), {(X_RS, faulted("0")): {UNIT: "skipped"}})
    assert f"the new test {UNIT}::new catches none of the 0 faults run" in report.problems
    assert f"not run, the target was skipped: {X_RS}: replace one -> u32 with 0" in report.proof


def test_a_selector_that_matches_no_test_is_not_run(repo: Repo, proof_bazel: ProofBazel) -> None:
    report = prove(repo, proof_bazel, lister_of("0"), {(X_RS, faulted("0")): {UNIT: {"old": "ok"}}})
    assert f"the new test {UNIT}::new catches none of the 0 faults run" in report.problems
    assert f"not run, no test matched the selector: {UNIT}::new under {X_RS}: replace one -> u32 with 0" in report.proof


def test_a_fault_that_does_not_build_is_counted_not_caught(repo: Repo, proof_bazel: ProofBazel) -> None:
    report = prove(repo, proof_bazel, lister_of("0", "2"), {(X_RS, faulted("0")): {UNIT: "not_built"}, (X_RS, faulted("2")): BROKEN})
    assert report.problems == []
    assert f"did not compile: {X_RS}: replace one -> u32 with 0" in report.proof
    assert f"caught: {UNIT}::new: 1 fault, the first: {X_RS}: replace one -> u32 with 2" in report.proof


def test_a_test_that_hangs_is_counted_hung_not_caught(repo: Repo, proof_bazel: ProofBazel) -> None:
    report = prove(repo, proof_bazel, lister_of("0"), {(X_RS, faulted("0")): {UNIT: "timeout"}})
    assert f"hung: {X_RS}: replace one -> u32 with 0 ({UNIT}::new)" in report.proof
    assert any("catches none" in p for p in report.problems)
    assert "--test_timeout=60" in proof_bazel.selected("new")[-1]


def test_the_file_is_put_back_after_a_failed_run(repo: Repo, proof_bazel: ProofBazel) -> None:
    def boom(cmd: list[str]) -> None:
        raise RuntimeError("bazel fell over")

    proof_bazel.during.append(boom)
    with pytest.raises(RuntimeError):
        prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    assert (repo.root / X_RS).read_text(encoding="utf-8") == X_LIB
    assert repo.git("status", "--porcelain") == ""


def test_no_fault_run_at_all_fails_the_gate(repo: Repo, proof_bazel: ProofBazel) -> None:
    report = prove(repo, proof_bazel, lister_of("0"), {(X_RS, faulted("0")): {UNIT: "not_built"}})
    assert "no fault ran under Bazel: nothing is proved" in report.problems
    assert report.text().startswith("FAIL tests gate")


def test_a_test_caught_three_times_is_not_run_again(repo: Repo, proof_bazel: ProofBazel) -> None:
    under = {(X_RS, faulted(r)): BROKEN for r in "0234"}
    report = prove(repo, proof_bazel, lister_of(*"0234"), under)
    assert report.problems == []
    assert (
        len(proof_bazel.selected("new")) == gate.REPEATS + 1 + 3 * gate.CATCH_RUNS
    )  # alone, the control, then each catch run CATCH_RUNS times
    assert "not run, every new test had caught three: 1 fault" in report.proof


def test_faults_past_the_limit_are_left_out(repo: Repo, proof_bazel: ProofBazel, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(gate, "LIMITS", {"native": 2})
    under = {(X_RS, faulted(r)): {UNIT: {"old": "ok", "new": "ok"}, RULES: "script"} for r in "023"}
    report = prove(repo, proof_bazel, lister_of(*"023"), under)
    assert f"left out by the limit: 1 fault: {X_RS}: replace one -> u32 with 3" in report.proof
    assert len(proof_bazel.selected("new")) == gate.REPEATS + 1 + 2  # alone, the control, two faults


def test_faults_that_start_after_the_deadline_are_left_out(repo: Repo, proof_bazel: ProofBazel) -> None:
    ticks = iter([0] * (gate.REPEATS + 1) + list(range(1000, 100_000, 1000)))  # the solo runs and the control at 0, then 1000, 2000
    under = {(X_RS, faulted(r)): NEW_PASSING for r in "023"}
    report = prove(repo, proof_bazel, lister_of(*"023"), under, clock=lambda: float(next(ticks)))
    assert f"left out by the limit: 2 faults: {X_RS}: replace one -> u32 with 2; {X_RS}: replace one -> u32 with 3" in report.proof


def test_the_limits_keep_their_cargo_era_values() -> None:
    assert (gate.LIMITS["native"], gate.DEADLINE, gate.CAUGHT_ENOUGH, gate.NATIVE_TIMEOUT) == (40, 30 * 60, 3, 60)


def note_of(repo: Repo) -> Path:
    return Path(repo.git("rev-parse", "--absolute-git-dir")) / "factory-faults.json"


def test_the_gate_notes_the_fault_it_holds_and_drops_the_note_after(repo: Repo, proof_bazel: ProofBazel) -> None:
    seen: list[str | None] = []
    proof_bazel.during.append(lambda cmd: seen.append(json.loads(note_of(repo).read_text(encoding="utf-8"))["fault"]))
    prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    assert seen and set(seen) == {X_RS} and not note_of(repo).exists()


def test_a_stopped_run_leaves_a_note_and_the_next_gate_refuses(repo: Repo, proof_bazel: ProofBazel) -> None:
    base = commit_fake(repo, OLD, BASE_FILES)
    commit_fake(repo, NEW_PASSING, PROVED_FILES)
    note_of(repo).write_text(json.dumps({"head": "abc", "fault": X_RS}), encoding="utf-8")
    with pytest.raises(gate.Refused, match=f"a tests gate was stopped while it held a fault in {X_RS}"):
        gate.Gate(repo.root, runner=proof_bazel).tests(base, faults_file(repo, json.dumps(X_PLAN)), lister=lister_of("0"))
    assert proof_bazel.of("test") == []


FTL = "crates/x/i18n/en.ftl"


def test_an_ftl_fault_runs_the_owning_crates_unit_target(repo: Repo, proof_bazel: ProofBazel) -> None:
    import faults

    source = "hello = Hello\n"
    removed = faults.ftl_faults(source, "hello", FTL)[0]
    text = source[: removed.start] + removed.replacement + source[removed.end :]
    plan = {"ftl": [{"file": FTL, "messages": ["hello"]}]}
    report = prove(repo, proof_bazel, lister_of(), {(FTL, text): BROKEN}, plan, base_files={**BASE_FILES, FTL: source})
    assert report.problems == []
    assert f"caught: {UNIT}::new: 1 fault, the first: {FTL}: remove the message hello" in report.proof
    assert [cmd for cmd in proof_bazel.selected("new") if UNIT in cmd]


def test_a_fault_in_another_crate_is_not_run_against_a_test(repo: Repo, proof_bazel: ProofBazel) -> None:
    other = "crates/y/src/lib.rs"
    files = {**BASE_FILES, other: X_LIB}
    report = prove(
        repo,
        proof_bazel,
        lister_of("0", file=other),
        {(other, faulted("0")): BROKEN},
        {"rust": [{"file": other, "functions": ["one"]}]},
        base_files=files,
    )
    assert f"the new test {UNIT}::new catches none of the 0 faults run" in report.problems
    assert f"not run, no new test is in the crate of: {other}: replace one -> u32 with 0" in report.proof
    assert len(proof_bazel.selected("new")) == gate.REPEATS  # only the runs alone


def test_a_fault_in_a_test_file_is_left_out(repo: Repo, proof_bazel: ProofBazel) -> None:
    tests = "crates/x/src/tests.rs"
    plan = {"rust": [{"file": tests, "functions": ["one"]}]}
    report = prove(repo, proof_bazel, lister_of("0", file=tests), None, plan)
    assert f"not run, it is in a test file: {tests}: replace one -> u32 with 0" in report.proof
    assert len(proof_bazel.selected("new")) == gate.REPEATS  # only the runs alone


@pytest.mark.parametrize(
    "body",
    [
        'let s = std::fs::read_to_string("crates/x/src/lib.rs").unwrap();\n    assert!(s.contains("1"));',
        'let s = fs::read("crates/x/src/lib.rs").unwrap();\n    assert!(!s.is_empty());',
        'let f = File::open("src/lib.rs").unwrap();\n    drop(f);',
        'let out = Command::new("grep").output().unwrap();\n    drop(out);',
        'let f = std::fs::File::open("src/lib.rs").unwrap();\n    drop(f);',
        'let out = std::process::Command::new("grep").output().unwrap();\n    drop(out);',
        'let d = std::env::var("CARGO_MANIFEST_DIR").unwrap();\n    assert!(!d.is_empty());',
        "assert_eq!(super::one(), 1);\n    let _ = read_to_string;",
    ],
)
def test_a_new_test_that_reads_files_catches_nothing_that_counts(repo: Repo, proof_bazel: ProofBazel, body: str) -> None:
    head = {"crates/x/src/tests.rs": OLD_TESTS + f"\n#[test]\nfn new() {{\n    {body}\n}}\n"}
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files=head)
    assert f"the new test {UNIT}::new reads files, so its catches prove nothing" in report.problems
    assert proof_bazel.selected("new") == []  # not run at all


def test_a_new_test_whose_text_cannot_be_found_is_not_judged_a_catcher(repo: Repo, proof_bazel: ProofBazel) -> None:
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files={"crates/x/src/tests.rs": OLD_TESTS})
    assert f"the new test {UNIT}::new: its text is not among the changed files, so its catches prove nothing" in report.problems


def test_a_test_is_judged_by_its_own_text_not_the_files_others_read(repo: Repo, proof_bazel: ProofBazel) -> None:
    head = {"crates/x/src/tests.rs": OLD_TESTS.replace("assert_eq!(super::one(), 1);", 'let _ = std::fs::read("a");') + NEW_TEST}
    base = {**BASE_FILES, "crates/x/src/tests.rs": head["crates/x/src/tests.rs"].replace(NEW_TEST, "")}
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files=head, base_files=base)
    assert report.problems == [], report.problems  # `old` reads a file at the base already: only added text is judged


def test_a_proof_made_at_this_head_is_kept(repo: Repo, proof_bazel: ProofBazel) -> None:
    prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    head = repo.git("rev-parse", "HEAD")
    base = repo.git("rev-parse", "HEAD~1")
    before = len(proof_bazel.selected("new"))
    report = gate.Gate(repo.root, runner=proof_bazel).tests(base, faults_file(repo, json.dumps(X_PLAN)), proved=head, lister=lister_of("0"))
    assert report.problems == []
    assert any(line.startswith(f"the faults were run at {head}") for line in report.proof)
    assert len(proof_bazel.selected("new")) == before + gate.REPEATS  # alone again, under no fault


def test_a_proved_head_that_is_not_a_commit_runs_the_faults_again(repo: Repo, proof_bazel: ProofBazel) -> None:
    prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    base = repo.git("rev-parse", "HEAD~1")
    report = gate.Gate(repo.root, runner=proof_bazel).tests(
        base, faults_file(repo, json.dumps(X_PLAN)), proved="0" * 40, lister=lister_of("0")
    )
    assert report.problems == []
    assert any(line.startswith("the faults run again: ") for line in report.proof)
    assert any(line.startswith("caught: ") for line in report.proof)


def test_a_bad_plan_fault_is_a_problem_not_a_pass(repo: Repo, proof_bazel: ProofBazel) -> None:
    report = prove(repo, proof_bazel, lister_of(), CAUGHT, {"rust": [{"file": "crates/x/src/nowhere.rs", "functions": ["one"]}]})
    assert report.problems and all(p.startswith("the plan's faults: ") for p in report.problems)


# ---- the control run, repeatability, bounded builds, and what Bazel's results may not be taken for ----

PURE = {"crates/x/src/tests.rs": OLD_TESTS + NEW_TEST}
READS_SOURCE = (X_RS, ({"new"}, X_LIB))  # `new` fails whenever the product's source is not what it was
READS = f"the new test {UNIT}::new reads files, so its catches prove nothing"


def body_of(inner: str, outer: str = "") -> dict[str, str | None]:
    """The head's tests.rs with a new test `new` whose body is `inner`, in a module with `outer` before it when given."""
    test = f"#[test]\nfn new() {{\n    {inner}\n}}\n"
    text = f"mod probe {{\n    {outer}\n\n    {test.replace(chr(10), chr(10) + '    ').rstrip()}\n}}\n" if outer else test
    return {"crates/x/src/tests.rs": OLD_TESTS + "\n" + text}


def test_a_test_that_fails_when_the_source_only_changes_is_refused_whatever_its_spelling(repo: Repo, proof_bazel: ProofBazel) -> None:
    """The control run: the test runs once more under a comment added to the faulted file, and must pass."""
    proof_bazel.sensitive = dict([READS_SOURCE])
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files=PURE)
    assert READS in report.problems
    assert not [line for line in report.proof if line.startswith("caught:")]
    assert (repo.root / X_RS).read_text(encoding="utf-8") == X_LIB


def test_a_pure_test_passes_the_control_run(repo: Repo, proof_bazel: ProofBazel) -> None:
    proof_bazel.sensitive = {X_RS: (set(), X_LIB)}
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files=PURE)
    assert report.problems == []


def test_the_control_runs_once_for_each_faulted_file(repo: Repo, proof_bazel: ProofBazel) -> None:
    seen: list[str] = []
    proof_bazel.during.append(lambda cmd: None)
    proof_bazel.sensitive = {X_RS: (set(), X_LIB)}
    under = {(X_RS, faulted(r)): BROKEN for r in "02"}
    prove(repo, proof_bazel, lister_of("0", "2"), under, head_files=PURE)
    # alone, one control (both faults are in the same file), two faults twice
    assert len(proof_bazel.selected("new")) == gate.REPEATS + 1 + 2 * gate.CATCH_RUNS, seen


@pytest.mark.parametrize(
    ("inner", "outer"),
    [
        ('let n = read("crates/x/src/lib.rs").unwrap().len();\n    assert!(n > 0);', "use std::fs::read;"),
        ('let n = std::path::Path::new("crates/x/src/lib.rs").metadata().unwrap().len();\n    assert!(n > 0);', ""),
        ('let n = std::fs/**/::read("crates/x/src/lib.rs").unwrap().len();\n    assert!(n > 0);', ""),
        ('let n = <File>::open("crates/x/src/lib.rs").unwrap().metadata().unwrap().len();\n    assert!(n > 0);', "use std::fs::File;"),
        ('let _ = <Command>::new("true").status();', "use std::process::Command;"),
        ("let n = env::vars().count();\n    assert!(n > 0);", "use std::env;"),
        ('let n = std::path::Path::new("crates/x/src/lib.rs").canonicalize().unwrap();\n    drop(n);', ""),
        ('let m = std::fs::symlink_metadata("crates/x/src/lib.rs").unwrap();\n    drop(m);', ""),
        ('let n = std/**/::fs::read("crates/x/src/lib.rs").unwrap().len();\n    assert!(n > 0);', ""),
    ],
)
def test_every_way_to_read_the_product_source_is_refused_end_to_end(repo: Repo, proof_bazel: ProofBazel, inner: str, outer: str) -> None:
    proof_bazel.sensitive = dict([READS_SOURCE])
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files=body_of(inner, outer))
    assert READS in report.problems, report.problems
    assert not [line for line in report.proof if line.startswith("caught:")]


def test_a_comment_is_no_part_of_the_code_the_rules_read(repo: Repo, proof_bazel: ProofBazel) -> None:
    inner = "// std::fs::read and File::open are not called here\n    assert_eq!(super::one(), 1);"
    proof_bazel.sensitive = {X_RS: (set(), X_LIB)}
    assert prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files=body_of(inner)).problems == []


def test_without_comments_keeps_strings_and_blanks_comments() -> None:
    src = 'let a = "// not a comment"; // std::fs\nlet b = 1; /* use std::fs; /* nested */ */ let c = 2;'
    out = gate.without_comments(src)
    assert '"// not a comment"' in out and "std::fs" not in out and "nested" not in out and "let c = 2;" in out
    assert len(out) == len(src)


def test_a_test_that_fails_unfaulted_now_and_then_is_not_repeatable(repo: Repo, proof_bazel: ProofBazel) -> None:
    proof_bazel.solo = [NEW_PASSING] * (gate.REPEATS - 1) + [BROKEN]
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    assert f"the new test {UNIT}::new is not repeatable" in report.problems


def test_a_catch_counts_only_when_the_fault_fails_it_every_time(repo: Repo, proof_bazel: ProofBazel) -> None:
    under = {(X_RS, faulted("0")): [BROKEN, NEW_PASSING]}
    report = prove(repo, proof_bazel, lister_of("0"), under)
    assert f"the new test {UNIT}::new catches none of the 1 fault run" in report.problems
    assert f"failed once and passed on a re-run: {X_RS}: replace one -> u32 with 0 ({UNIT}::new)" in report.proof


def test_a_catch_that_fails_two_runs_of_three_is_no_catch(repo: Repo, proof_bazel: ProofBazel) -> None:
    assert gate.CATCH_RUNS == 3
    under = {(X_RS, faulted("0")): [BROKEN, BROKEN, NEW_PASSING]}
    report = prove(repo, proof_bazel, lister_of("0"), under)
    assert f"the new test {UNIT}::new catches none of the 1 fault run" in report.problems
    assert len(proof_bazel.selected("new")) == gate.REPEATS + 1 + 3


def test_a_faulted_run_that_never_answers_is_hung_and_the_file_is_put_back(repo: Repo, proof_bazel: ProofBazel) -> None:
    proof_bazel.slow = {(X_RS, faulted("0"))}
    report = prove(repo, proof_bazel, lister_of("0"), None)
    assert f"hung: {X_RS}: replace one -> u32 with 0 ({UNIT}::new)" in report.proof
    assert (repo.root / X_RS).read_text(encoding="utf-8") == X_LIB
    assert proof_bazel.timeouts and all(t == gate.BUILD_TIMEOUT + gate.NATIVE_TIMEOUT for t in proof_bazel.timeouts)


def test_run_kills_a_command_that_outlives_its_timeout(tmp_path: Path) -> None:
    code, out = gate.run(["sh", "-c", "sleep 30 & echo $! > pid; wait"], tmp_path, timeout=0.5)
    assert code == gate.TIMED_OUT
    pid = int((tmp_path / "pid").read_text())
    with pytest.raises(ProcessLookupError):
        for _ in range(50):
            os.kill(pid, 0)  # the child of the shell, in the same group, is gone too
            import time

            time.sleep(0.1)


def test_a_signal_during_a_fault_run_puts_the_file_back_and_the_handlers_too(repo: Repo, proof_bazel: ProofBazel) -> None:
    import signal

    before = {sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGINT)}
    proof_bazel.during.append(lambda cmd: signal.raise_signal(signal.SIGTERM))
    with pytest.raises(KeyboardInterrupt):
        prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    assert (repo.root / X_RS).read_text(encoding="utf-8") == X_LIB
    assert not note_of(repo).exists()
    assert {sig: signal.getsignal(sig) for sig in before} == before


def test_a_run_stopped_at_the_second_fault_puts_the_file_back_and_takes_its_note_away(repo: Repo, proof_bazel: ProofBazel) -> None:
    """An exception or a signal the process handles runs the `finally`s: the file is back and the note gone. Only a kill the
    process cannot catch (SIGKILL, a power cut) leaves the note, which the next gate refuses on (see
    `test_a_stopped_run_leaves_a_note_and_the_next_gate_refuses`)."""
    runs: list[int] = []

    def stop_second(cmd: list[str]) -> None:
        runs.append(1)
        if len(runs) == gate.CATCH_RUNS + 1:  # the 2nd fault (the control run is no run of a fault; each catch runs CATCH_RUNS times)
            raise KeyboardInterrupt

    proof_bazel.during.append(stop_second)
    under = {(X_RS, faulted(r)): BROKEN for r in "02"}
    with pytest.raises(KeyboardInterrupt):
        prove(repo, proof_bazel, lister_of("0", "2"), under)
    assert (repo.root / X_RS).read_text(encoding="utf-8") == X_LIB
    assert not note_of(repo).exists() and repo.git("status", "--porcelain") == ""


def test_faults_in_test_files_and_other_crates_do_not_use_up_the_limit(
    repo: Repo, proof_bazel: ProofBazel, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(gate, "LIMITS", {"native": 1})
    tests_rs = "crates/x/src/tests.rs"

    def both(files: list[str]) -> list[dict]:
        return [x_fault("0", tests_rs), x_fault("0", X_RS)]

    plan = {"rust": [{"file": tests_rs, "functions": ["one"]}, {"file": X_RS, "functions": ["one"]}]}
    report = prove(repo, proof_bazel, both, CAUGHT, plan)
    assert report.problems == []
    assert f"caught: {UNIT}::new: 1 fault, the first: {X_RS}: replace one -> u32 with 0" in report.proof
    assert f"not run, it is in a test file: {tests_rs}: replace one -> u32 with 0" in report.proof


@pytest.mark.parametrize(
    ("how", "line"),
    [
        ("cached", "crashed"),
        ("retried", "crashed"),
        ("flaky", "crashed"),
    ],
)
def test_a_cached_retried_or_flaky_result_is_no_catch(repo: Repo, proof_bazel: ProofBazel, how: str, line: str) -> None:
    under = {(X_RS, faulted("0")): {UNIT: (how, {"old": "ok", "new": "failed"}), RULES: "script"}}
    report = prove(repo, proof_bazel, lister_of("0"), under)
    assert any(p.startswith(f"the new test {UNIT}::new catches none") for p in report.problems)
    assert f"{line}: {X_RS}: replace one -> u32 with 0 ({UNIT}::new)" in report.proof


def test_a_bazel_that_crashes_is_no_catch(repo: Repo, proof_bazel: ProofBazel) -> None:
    proof_bazel.exits = {(X_RS, faulted("0")): 36}  # a local environmental error
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    assert f"crashed: {X_RS}: replace one -> u32 with 0 ({UNIT}::new)" in report.proof
    assert "no fault ran under Bazel: nothing is proved" in report.problems


# ---- the second round: helpers that read files, the process group, the wait for Bazel, the stop ----

CONTROLLED = X_LIB + "\n// the control run: no change of behaviour\n"
GUARD = (
    "\n#[cfg(test)]\nmod guard_sources {\n    pub fn sources() -> String {\n"
    '        std::fs::read_to_string("src/lib.rs").unwrap()\n    }\n}\n'
)
HELPERS = "\npub fn via() -> String {\n    guard_sources::sources()\n}\n\npub fn helper() -> u32 {\n    1\n}\n"
GUARDED_LIB = X_LIB + GUARD + HELPERS


def guarded(replacement: str) -> str:
    return GUARDED_LIB.replace("    1\n", f"    {replacement}\n", 1)


def with_guard(repo: Repo, bazel: ProofBazel, inner: str) -> gate.Report:
    """The base has a test-only module that reads the crate's own source (CityLoom's `guard_sources`), and a new test calls it."""
    bazel.under = {}
    files = {**BASE_FILES, X_RS: GUARDED_LIB}
    under = {(X_RS, guarded("0")): BROKEN}
    return prove(repo, bazel, lister_of("0"), under, head_files=body_of(inner), base_files=files)


@pytest.mark.parametrize(
    ("inner", "called"),
    [
        ('assert!(crate::guard_sources::sources().contains("1"));', "guard_sources"),
        ('assert!(crate::via().contains("1"));', "guard_sources"),
    ],
)
def test_a_test_that_calls_a_helper_that_reads_files_is_refused(repo: Repo, proof_bazel: ProofBazel, inner: str, called: str) -> None:
    report = with_guard(repo, proof_bazel, inner)
    reason = [p for p in report.problems if p.startswith(f"the new test {UNIT}::new calls ")]
    assert reason and reason[0].endswith("which reads files, so its catches prove nothing"), report.problems
    assert not [line for line in report.proof if line.startswith("caught:")]


def test_a_helper_that_reaches_a_reader_is_a_reader_too(repo: Repo, proof_bazel: ProofBazel) -> None:
    report = with_guard(repo, proof_bazel, 'assert!(crate::via().contains("1"));')
    assert f"the new test {UNIT}::new calls via, which reads files, so its catches prove nothing" in report.problems


def test_a_test_that_reads_a_csv_from_a_path_is_refused(repo: Repo, proof_bazel: ProofBazel) -> None:
    inner = 'let rows = csv::ReaderBuilder::new().from_path("/abs/path/lib.rs");\n    assert!(rows.is_ok());'
    proof_bazel.sensitive = {}
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files=body_of(inner))
    assert READS in report.problems


def test_a_test_that_calls_a_helper_that_does_not_read_files_is_accepted(repo: Repo, proof_bazel: ProofBazel) -> None:
    files = {**BASE_FILES, X_RS: GUARDED_LIB}
    report = prove(
        repo,
        proof_bazel,
        lister_of("0"),
        {(X_RS, guarded("0")): BROKEN},
        head_files=body_of("assert_eq!(crate::helper(), 1);"),
        base_files=files,
    )
    assert report.problems == [], report.problems


def test_readers_of_finds_the_functions_and_modules_that_read_and_what_reaches_them() -> None:
    src = (
        "use std::fs::read;\n"
        "pub fn plain() -> u32 { 1 }\n"
        'fn slurp() -> Vec<u8> { read("a").unwrap() }\n'
        "fn hop() -> usize { slurp().len() }\n"
        'mod inner { pub fn deep() -> String { std::fs::read_to_string("b").unwrap() } pub fn pure() {} }\n'
        '// fn commented() { std::fs::read("c") }\n'
    )
    assert gate.readers_of([src]) == {"slurp", "hop", "inner", "deep"}


def test_control_that_does_not_build_or_hangs_is_a_refusal(repo: Repo, proof_bazel: ProofBazel) -> None:
    broken = prove(repo, proof_bazel, lister_of("0"), {(X_RS, CONTROLLED): {UNIT: "not_built"}, **CAUGHT}, head_files=PURE)
    assert f"the new test {UNIT}::new does not pass under a change that leaves its behaviour as it was (no_compile)" in broken.problems


def test_control_that_hangs_is_a_refusal(repo: Repo, proof_bazel: ProofBazel) -> None:
    proof_bazel.slow = {(X_RS, CONTROLLED)}
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files=PURE)
    assert f"the new test {UNIT}::new does not pass under a change that leaves its behaviour as it was (hung)" in report.problems


def test_the_control_only_adds_a_comment_at_the_end(repo: Repo, proof_bazel: ProofBazel) -> None:
    seen: list[str] = []
    proof_bazel.under = {}
    proof_bazel.during.append(lambda cmd: None)
    original = proof_bazel._tests

    def spy(path: Path) -> dict:
        text = (path / X_RS).read_text(encoding="utf-8")
        if text != X_LIB and "--test_arg=--exact" in proof_bazel.current:
            seen.append(text)
        return original(path)

    proof_bazel._tests = spy  # type: ignore[method-assign]
    prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files=PURE)
    assert CONTROLLED in seen  # the control, and nothing before the file's first line is changed
    assert all(text.startswith("pub fn one()") for text in seen)


def test_a_use_of_std_fs_is_refused_though_the_control_passes(repo: Repo, proof_bazel: ProofBazel) -> None:
    proof_bazel.sensitive = {X_RS: (set(), X_LIB)}  # nothing is sensitive: the control passes
    inner = 'let n = read("crates/x/src/lib.rs").unwrap().len();\n    assert!(n > 0);'
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT, head_files=body_of(inner, "use std::fs::read;"))
    assert READS in report.problems


def test_a_random_test_has_to_fail_three_times_in_three_to_count(repo: Repo, proof_bazel: ProofBazel) -> None:
    assert gate.REPEATS == 10
    under = {(X_RS, faulted("0")): [BROKEN, BROKEN, BROKEN]}
    assert prove(repo, proof_bazel, lister_of("0"), under).problems == []


def test_run_kills_the_whole_group_of_a_command_that_outlives_its_timeout(tmp_path: Path) -> None:
    import time

    shell = "(sleep 1.5; echo late > marker) & sleep 30"
    code, _ = gate.run(["sh", "-c", shell], tmp_path, timeout=0.3)
    assert code == gate.TIMED_OUT
    time.sleep(2.5)
    assert not (tmp_path / "marker").exists()  # the child of the shell died with it


def test_run_kills_the_whole_group_when_the_caller_is_interrupted(tmp_path: Path) -> None:
    import signal
    import time

    def stop(signum: int, frame: object) -> None:
        raise KeyboardInterrupt

    saved = signal.signal(signal.SIGALRM, stop)
    try:
        signal.setitimer(signal.ITIMER_REAL, 0.3)
        with pytest.raises(KeyboardInterrupt):
            gate.run(["sh", "-c", "(sleep 1.5; echo late > marker) & sleep 30"], tmp_path, timeout=60)
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, saved)
    time.sleep(2.5)
    assert not (tmp_path / "marker").exists()


def test_after_a_kill_the_gate_waits_for_bazel_before_the_file_is_put_back(repo: Repo, proof_bazel: ProofBazel) -> None:
    proof_bazel.slow = {(X_RS, faulted("0"))}
    at_info: list[str] = []
    original = proof_bazel.__call__

    def watch(cmd: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: float | None = None) -> tuple[int, str]:
        if cmd[:2] == ["bazel", "info"]:
            at_info.append((repo.root / X_RS).read_text(encoding="utf-8"))
            assert timeout == gate.SETTLE_TIMEOUT
        return original(cmd, cwd, env, timeout)

    report = gate.Gate(repo.root, runner=watch)
    proof_bazel.under = {}
    base = commit_fake(repo, OLD, BASE_FILES)
    commit_fake(repo, NEW_PASSING, PROVED_FILES)
    report = report.tests(base, faults_file(repo, json.dumps(X_PLAN)), lister=lister_of("0"))
    assert at_info == [faulted("0")]  # still faulted when it asks: it waits for the server first
    assert f"hung: {X_RS}: replace one -> u32 with 0 ({UNIT}::new)" in report.proof


def test_a_bazel_that_does_not_stop_after_a_kill_keeps_the_note_and_refuses(repo: Repo, proof_bazel: ProofBazel) -> None:
    proof_bazel.slow = {(X_RS, faulted("0"))}
    proof_bazel.info_slow = True
    with pytest.raises(gate.Refused, match="did not stop after a run was killed"):
        prove(repo, proof_bazel, lister_of("0"), None)
    assert note_of(repo).exists()


def test_the_note_is_kept_when_the_worktree_is_not_clean_after_the_run(repo: Repo, proof_bazel: ProofBazel) -> None:
    proof_bazel.during.append(lambda cmd: (repo.root / "junk.txt").write_text("left behind"))
    prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    assert note_of(repo).exists()  # the file could not be shown to be as it was: the next gate refuses


def test_a_second_signal_while_the_file_is_put_back_is_ignored(
    repo: Repo, proof_bazel: ProofBazel, monkeypatch: pytest.MonkeyPatch
) -> None:
    import signal
    from contextlib import contextmanager

    original = contextmanager(gate.fl.applied.__wrapped__)

    @contextmanager
    def interrupted(repo_: Path, fault: object):  # a second signal lands as the file is put back
        try:
            with original(repo_, fault):
                yield
        finally:
            if fault.kind != "control":  # the control run is before the fault run that the first signal stops
                signal.raise_signal(signal.SIGTERM)

    proof_bazel.during.append(lambda cmd: signal.raise_signal(signal.SIGTERM))
    monkeypatch.setattr(gate.fl, "applied", interrupted)
    with pytest.raises(KeyboardInterrupt) as stopped:
        prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    assert proof_bazel.during and stopped.value.__context__ is None  # the second signal raised nothing over the first
    assert (repo.root / X_RS).read_text(encoding="utf-8") == X_LIB


def test_a_stopped_gate_exits_with_the_signals_code_not_a_traceback(
    repo: Repo, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    def stopped(self: gate.Gate, *args: object, **kwargs: object) -> gate.Report:
        raise gate.Stopped(15)

    monkeypatch.setattr(gate.Gate, "tests", stopped)
    args = ["tests", "--main", str(CHECKOUT), "--repo", str(repo.root), "--base", "b", "--faults", "p.md"]
    assert gate.main(args) == 128 + 15
    assert capsys.readouterr().out.startswith("STOPPED tests gate")


# ---- the third round: the reader rule follows calls, the solo runs share the deadline, the signal path settles ----


def test_readers_of_does_not_take_a_type_a_string_or_a_method_for_a_reader_and_takes_a_test_that_reads() -> None:
    src = (
        "use std::path::Path;\n"
        "use std::fs::read;\n"
        "fn takes(p: &Path) -> bool { p.is_absolute() }\n"
        'fn load() -> Vec<u8> { read("x").unwrap() }\n'
        'fn text() -> &\'static str { "load(" }\n'
        "fn method(s: S) -> u8 { s.load() }\n"
        "fn calls_it() -> Vec<u8> { load() }\n"
        "fn by_path() -> Vec<u8> { self::load() }\n"
        '#[test]\nfn a_test() { read("y").unwrap(); }\n'
        "fn uses_the_test() { a_test() }\n"
        'mod tests { fn inside() { read("z").unwrap(); } }\n'
        'fn mentions() -> &\'static str { "Path" }\n'
    )
    assert gate.readers_of([src]) == {"load", "calls_it", "by_path", "inside", "a_test", "uses_the_test"}


def test_a_method_call_is_not_refused_whatever_the_name_of_a_reader(repo: Repo, proof_bazel: ProofBazel) -> None:
    files = {**BASE_FILES, X_RS: X_LIB + '\npub fn contains() -> String {\n    std::fs::read_to_string("a").unwrap()\n}\n'}
    under = {(X_RS, X_LIB.replace("    1\n", "    0\n") + files[X_RS][len(X_LIB) :]): BROKEN}
    inner = 'assert!(String::from("a1").contains("1"));'
    report = prove(repo, proof_bazel, lister_of("0"), under, head_files=body_of(inner), base_files=files)
    assert report.problems == [], report.problems


def test_the_solo_runs_share_the_deadline(repo: Repo, proof_bazel: ProofBazel) -> None:
    ticks = iter(range(0, 100_000, 1000))
    report = prove(repo, proof_bazel, lister_of("0"), CAUGHT, clock=lambda: float(next(ticks)))
    assert f"the new test {UNIT}::new could not be repeated in time" in report.problems
    assert report.text().startswith("FAIL tests gate")
    assert len(proof_bazel.selected("new")) < gate.REPEATS


def test_a_signal_during_a_fault_run_waits_for_bazel_before_the_file_is_put_back(repo: Repo, proof_bazel: ProofBazel) -> None:
    import signal

    at_info: list[str] = []
    original = proof_bazel.__call__

    def watch(cmd: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: float | None = None) -> tuple[int, str]:
        if cmd[:2] == ["bazel", "info"]:
            at_info.append((repo.root / X_RS).read_text(encoding="utf-8"))
        return original(cmd, cwd, env, timeout)

    proof_bazel.during.append(lambda cmd: signal.raise_signal(signal.SIGTERM))
    proof_bazel.under = dict(CAUGHT)
    base = commit_fake(repo, OLD, BASE_FILES)
    commit_fake(repo, NEW_PASSING, PROVED_FILES)
    with pytest.raises(KeyboardInterrupt):
        gate.Gate(repo.root, runner=watch).tests(base, faults_file(repo, json.dumps(X_PLAN)), lister=lister_of("0"))
    assert at_info == [faulted("0")]  # still faulted when it asks
    assert (repo.root / X_RS).read_text(encoding="utf-8") == X_LIB
    assert not note_of(repo).exists()


@pytest.mark.parametrize("code", [2, 127, gate.TIMED_OUT])
def test_a_signal_when_bazel_does_not_settle_keeps_the_note(repo: Repo, proof_bazel: ProofBazel, code: int) -> None:
    import signal

    proof_bazel.info_code = code
    proof_bazel.during.append(lambda cmd: signal.raise_signal(signal.SIGTERM))
    with pytest.raises(KeyboardInterrupt):
        prove(repo, proof_bazel, lister_of("0"), CAUGHT)
    assert note_of(repo).exists()
    assert (repo.root / X_RS).read_text(encoding="utf-8") == X_LIB


def test_a_bazel_that_cannot_run_the_settle_command_keeps_the_note(repo: Repo, proof_bazel: ProofBazel) -> None:
    proof_bazel.slow = {(X_RS, faulted("0"))}
    proof_bazel.info_code = 2
    with pytest.raises(gate.Refused):
        prove(repo, proof_bazel, lister_of("0"), None)
    assert note_of(repo).exists()


def test_the_control_runs_only_for_the_files_of_the_faults_that_the_limit_keeps(
    repo: Repo, proof_bazel: ProofBazel, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(gate, "LIMITS", {"native": 1})
    other = "crates/x/src/other.rs"
    files = {**BASE_FILES, other: X_LIB}

    def both(listed: list[str]) -> list[dict]:
        return [x_fault("0", X_RS), x_fault("0", other)]

    plan = {"rust": [{"file": X_RS, "functions": ["one"]}, {"file": other, "functions": ["one"]}]}
    report = prove(repo, proof_bazel, both, CAUGHT, plan, base_files=files)
    assert report.problems == [], report.problems
    assert len(proof_bazel.selected("new")) == gate.REPEATS + 1 + gate.CATCH_RUNS  # one control, one fault


# ---- the fourth round: what the third round let through, and the std types ----

SUPPORT = "crates/x/src/support.rs"


def refused_as(report: gate.Report, called: str) -> bool:
    return f"the new test {UNIT}::new calls {called}, which reads files, so its catches prove nothing" in report.problems


def run_new(repo: Repo, bazel: ProofBazel, extra: dict[str, str], inner: str, prefix: str = "") -> gate.Report:
    base = {**BASE_FILES, **extra, "crates/x/src/tests.rs": prefix + OLD_TESTS}
    head = {"crates/x/src/tests.rs": prefix + OLD_TESTS + f"\n#[test]\nfn new() {{\n    {inner}\n}}\n"}
    return prove(repo, bazel, lister_of("0"), CAUGHT, head_files=head, base_files=base)


def test_a_new_test_that_calls_an_old_test_that_reads_files_is_refused(repo: Repo, proof_bazel: ProofBazel) -> None:
    old = '#[test]\nfn src_has_one() {\n    assert!(std::fs::read_to_string("src/lib.rs").unwrap().contains("1"));\n}\n'
    assert refused_as(run_new(repo, proof_bazel, {}, "src_has_one();", old), "src_has_one")


def test_a_reader_that_shares_its_name_with_a_test_is_still_a_reader(repo: Repo, proof_bazel: ProofBazel) -> None:
    product = (
        'pub fn load() -> String {\n    std::fs::read_to_string("src/lib.rs").unwrap()\n}\n'
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn load() {\n        assert!(!super::load().is_empty());\n    }\n}\n"
    )
    assert refused_as(run_new(repo, proof_bazel, {SUPPORT: product}, 'assert!(crate::load().contains("1"));'), "load")


def test_an_alias_of_a_reading_import_is_a_reader_whatever_its_case(repo: Repo, proof_bazel: ProofBazel) -> None:
    product = (
        "use std::fs::File as Src;\nuse std::io::Read;\npub fn slurp() -> Vec<u8> {\n    let mut s = Vec::new();\n"
        '    Src::open("src/lib.rs").unwrap().read_to_end(&mut s).unwrap();\n    s\n}\n'
    )
    assert refused_as(run_new(repo, proof_bazel, {SUPPORT: product}, "assert!(!crate::slurp().is_empty());"), "slurp")
    assert gate.readers_of([product]) == {"slurp"}


@pytest.mark.parametrize("literal", ['cr"\\"', 'cr#"\\"#', 'c"\\""', 'br"\\"', 'b"\\""'])
def test_the_tokenizer_stays_in_step_across_c_and_byte_strings(literal: str) -> None:
    src = f'let q = {literal};\nlet code = 1;\nlet s = "x";\n'
    mask = gate.code_mask(src)
    start = src.index("let code")
    assert all(mask[start : start + len("let code = 1;")])
    assert not mask[src.index("x")]  # the next string is a string again


@pytest.mark.parametrize(
    "inner", ['let _q = cr"\\";\n    let _u = "//";\n    assert!(std::fs::read_to_string("src/lib.rs").unwrap().contains("1"));']
)
def test_a_c_raw_string_does_not_hide_a_read(repo: Repo, proof_bazel: ProofBazel, inner: str) -> None:
    assert READS in run_new(repo, proof_bazel, {}, inner).problems


def test_a_c_raw_string_does_not_hide_a_call_of_a_reader(repo: Repo, proof_bazel: ProofBazel) -> None:
    product = GUARD.replace("mod guard_sources", "pub mod guard_sources")
    inner = 'let _q = cr"\\";\n    ' + CALL_GUARD + '\n    let _r = "x";'
    assert refused_as(run_new(repo, proof_bazel, {SUPPORT: product}, inner), "guard_sources")


CALL_GUARD = 'assert!(crate::guard_sources::sources().contains("1"));'


def test_a_std_type_is_a_read_only_where_it_is_std(repo: Repo, proof_bazel: ProofBazel) -> None:
    own = "pub struct Path(pub u32);\nimpl Path {\n    pub fn new() -> Path {\n        Path(1)\n    }\n}\n"
    inner = "assert_eq!(crate::Path::new().0, 1);"
    assert run_new(repo, proof_bazel, {SUPPORT: own}, inner).problems == []
    std_one = "use std::path::Path;\npub fn is_there() -> bool {\n    true\n}\n"
    shown = run_new(repo, proof_bazel, {SUPPORT: std_one}, 'assert!(Path::new("a").is_relative());')
    assert READS in shown.problems


def test_a_name_that_only_ends_in_metadata_is_no_read(repo: Repo, proof_bazel: ProofBazel) -> None:
    assert run_new(repo, proof_bazel, {}, "assert_eq!(crate::from_metadata(), 1);").problems == []
    for read in ('std::fs::symlink_metadata("a")', "x.metadata()"):
        assert READS in run_new(repo, proof_bazel, {}, f"let _m = {read};").problems


def test_std_types_of_finds_the_std_types_a_crate_uses_and_does_not_define() -> None:
    a = "use std::path::{Path, PathBuf};\nuse std::fs::File;\nstruct Command;\nuse std::process::Command;\n"
    assert gate.std_types_of([a]) == {"Path", "PathBuf"}  # `File::` and `Command::` are `_READS`, whatever the crate defines
    assert gate.std_types_of(["use std::path::Path;\nstruct Path;\n"]) == set()
    assert gate.std_types_of(["use my::Path;\n"]) == set()


FILE_HELPER = 'pub fn slurp() -> String {\n    let _f = File::open("src/lib.rs").unwrap();\n    String::from("x")\n}\n'
COMMAND_HELPER = 'pub fn cat() -> Vec<u8> {\n    Command::new("cat").arg("src/lib.rs").output().unwrap().stdout\n}\n'


@pytest.mark.parametrize(
    "support",
    [
        # (a) one definition of the name anywhere in the crate does not switch the rule off
        "use std::process::Command;\n"
        + COMMAND_HELPER
        + "pub enum Command2 {}\npub mod other {\n    pub enum Command {\n        A,\n    }\n}\n",
        "use std::fs::File;\n" + FILE_HELPER + "pub struct File2;\nmod m {\n    pub struct File;\n}\n",
        "use std::process::Command;\n" + COMMAND_HELPER + "pub fn f() {\n    type Command = fn(u8);\n}\n",
        "use std::process::Command;\n" + COMMAND_HELPER + 'pub const DOC: &str = "struct Command";\n',
        # (b) the import is not spelled `use std::...File` in the same file
        "use super::*;\n" + COMMAND_HELPER,
        "use crate::support::File;\n" + FILE_HELPER,
        "use std::fs::*;\n" + FILE_HELPER,
        "use std::fs as f;\nuse f::File;\n" + FILE_HELPER,
        # (c) types that are not std's and read
        "use tokio::fs::File;\n" + FILE_HELPER,
        "use tokio::process::Command;\n" + COMMAND_HELPER,
        "use fs_err::File;\n" + FILE_HELPER,
        # (d) the same, renamed: the call no longer says `File` or `Command`, the `use` does
        "use tokio::process::Command as Cmd;\n" + COMMAND_HELPER.replace("Command::", "Cmd::"),
        "use fs_err::File as F;\n" + FILE_HELPER.replace("File::", "F::"),
        "use tokio::process::{\n    Child,\n    Command as Cmd,\n};\n" + COMMAND_HELPER.replace("Command::", "Cmd::"),
    ],
)
def test_a_file_or_command_helper_is_a_reader_whatever_the_crate_defines(repo: Repo, proof_bazel: ProofBazel, support: str) -> None:
    name = "slurp" if "slurp" in support else "cat"
    assert name in gate.readers_of([support])
    assert refused_as(run_new(repo, proof_bazel, {SUPPORT: support}, f"assert!(!crate::{name}().is_empty());"), name)


@pytest.mark.parametrize(
    ("inner", "head"),
    [
        ('let f = File::open("a");\n    drop(f);', "use tokio::fs::File;"),
        ('let c = Command::new("true");\n    drop(c);', "pub enum Command {\n    A,\n}"),
        ('let c = Command::new("true");\n    drop(c);', "use super::*;"),
    ],
)
def test_a_new_test_with_file_or_command_colons_reads_whatever_the_crate_defines(
    repo: Repo, proof_bazel: ProofBazel, inner: str, head: str
) -> None:
    assert READS in run_new(repo, proof_bazel, {SUPPORT: head + "\n"}, inner).problems


def test_file_and_command_colons_are_matched_on_word_boundaries_and_in_angle_brackets() -> None:
    for text in ("let _ = <File>::open(p);", "let _ = <std::fs::File>::open(p);", "Command ::new(x)", "<File as Read>::read(&mut f, b)"):
        assert gate._reads(text, set()), text
    for text in (
        "MyFile::new()",
        "CommandKind::A",
        "FileId::from(1)",
        "// File::open is not called",
        "use a::MyFile as F;",
        "use a::CommandKind as K;",
    ):
        assert not gate._reads(gate.without_comments(text), set()), text


@pytest.mark.parametrize(
    "sources",
    [
        ["use tokio::fs::File;\ntype F = File;\n" + FILE_HELPER.replace("File::", "F::")],
        ["pub use tokio::process::Command as Cmd;\n", "use crate::a::Cmd;\n" + COMMAND_HELPER.replace("Command::", "Cmd::")],
        ["use tokio::fs as tfs;\n" + FILE_HELPER.replace("File::open", "tfs::read")],
        [FILE_HELPER.replace("File::open", "fs_err::read")],
    ],
    ids=["a type alias", "a rename in another file", "a module renamed", "a crate's own functions"],
)
def test_the_spellings_the_docstring_says_are_not_seen(sources: list[str]) -> None:
    # Known holes, not wishes: when one is closed, the docstring of gate.py and docs/coordinator.md say otherwise.
    assert gate.readers_of(sources) == set()
