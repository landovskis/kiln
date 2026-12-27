"""Tests of batch.py: python3 -m unittest discover -s scripts -p 'test_*.py'."""

from __future__ import annotations

import contextlib
import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import batch


def bzl(version: str) -> str:
    return f'"""The product\'s version."""\n\nVERSION = "{version}"\n'


class Repo(unittest.TestCase):
    """A repository of its own, on `main`, holding version 1.2.3."""

    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.repo = Path(folder.name)
        self.git("init", "-q", "-b", "main")
        for name, value in (("user.name", "t"), ("user.email", "t@example.invalid"), ("commit.gpgsign", "false")):
            self.git("config", name, value)
        self.start = self.commit({"version.bzl": bzl("1.2.3"), "MODULE.bazel.lock": "{}\n", "crates/a.rs": "a\n"})

    def git(self, *args: str) -> str:
        done = subprocess.run(["git", *args], cwd=self.repo, check=True, capture_output=True, text=True)
        return done.stdout.strip()

    def commit(self, files: dict[str, str]) -> str:
        for name, text in files.items():
            path = self.repo / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "c")
        return self.git("rev-parse", "HEAD")

    def branch(self, name: str, files: dict[str, str]) -> str:
        """A commit on a new branch from the start, leaving `main` checked out."""
        self.git("checkout", "-q", "-b", name, self.start)
        head = self.commit(files)
        self.git("checkout", "-q", "main")
        return head

    def run_batch(self, *args: str) -> tuple[int, str]:
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = batch.main([args[0], "--repo", str(self.repo), *args[1:]])
        return code, out.getvalue().strip()


class Bump(Repo):
    def test_a_minor_bump_writes_version_bzl_alone(self) -> None:
        code, out = self.run_batch("bump", "--base", self.start, "--level", "minor", "--level", "patch")
        self.assertEqual((code, out), (0, "1.3.0"))
        self.assertEqual((self.repo / "version.bzl").read_text(encoding="utf-8"), bzl("1.3.0"))
        self.assertEqual(self.git("status", "--porcelain"), "M version.bzl")

    def test_the_version_raised_is_the_base_s_not_the_checked_out_one(self) -> None:
        self.commit({"version.bzl": bzl("7.0.0")})
        self.assertEqual(self.run_batch("bump", "--base", self.start, "--level", "patch"), (0, "1.2.4"))

    def test_no_level_leaves_the_version(self) -> None:
        self.assertEqual(self.run_batch("bump", "--base", self.start, "--level", "none"), (0, "1.2.3"))
        self.assertEqual(self.git("status", "--porcelain"), "")

    def test_a_major_release_is_not_batched(self) -> None:
        code, out = self.run_batch("bump", "--base", self.start, "--level", "major")
        self.assertEqual(code, 1)
        self.assertIn("major", out)

    def test_a_version_bzl_with_no_version_is_refused(self) -> None:
        base = self.commit({"version.bzl": "OTHER = 1\n"})
        code, out = self.run_batch("bump", "--base", base, "--level", "patch")
        self.assertEqual(code, 2)
        self.assertTrue(out.startswith("REFUSED "), out)


class Level(Repo):
    def level(self, head: str, body: str) -> tuple[int, str]:
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "body"
            path.write_text(body, encoding="utf-8")
            return self.run_batch("level", "--base", self.start, "--head", head, "--body-file", str(path))

    def test_the_description_s_line_is_the_level(self) -> None:
        head = self.branch("pr", {"crates/a.rs": "b\n"})
        self.assertEqual(self.level(head, "A fix.\r\n\r\nRelease: patch\r\n"), (0, "patch"))

    def test_without_a_line_the_level_is_the_head_s_own_bump(self) -> None:
        head = self.branch("pr", {"crates/a.rs": "b\n", "version.bzl": bzl("1.3.0")})
        self.assertEqual(self.level(head, "A feature."), (0, "minor"))

    def test_product_code_is_not_none(self) -> None:
        head = self.branch("pr", {"crates/a.rs": "b\n"})
        code, out = self.level(head, "Release: none")
        self.assertEqual(code, 1)
        self.assertTrue(out.startswith("the release level is none"), out)

    def test_documentation_and_ci_configuration_may_be_none(self) -> None:
        head = self.branch("pr", {"docs/a.md": "a\n", "scripts/ci/a.py": "a\n"})
        self.assertEqual(self.level(head, "Release: none"), (0, "none"))

    def test_two_different_lines_fail(self) -> None:
        head = self.branch("pr", {"crates/a.rs": "b\n"})
        self.assertEqual(self.level(head, "Release: patch\nRelease: minor\n")[0], 1)


class Merge(Repo):
    def merge(self, head: str) -> tuple[int, str]:
        return self.run_batch("merge", "--head", head, "--message", "Merge #1")

    def test_a_conflict_on_the_version_line_alone_keeps_the_branch_s(self) -> None:
        head = self.branch("pr", {"version.bzl": bzl("1.2.4"), "crates/b.rs": "b\n"})
        ours = self.commit({"version.bzl": bzl("1.3.0")})
        code, out = self.merge(head)
        self.assertEqual(code, 0, out)
        self.assertEqual((self.repo / "version.bzl").read_text(encoding="utf-8"), bzl("1.3.0"))
        self.assertEqual(self.git("log", "-1", "--format=%P"), f"{ours} {head}")
        self.assertEqual(self.git("status", "--porcelain"), "")

    def test_a_real_conflict_is_named_and_changes_nothing(self) -> None:
        head = self.branch("pr", {"crates/a.rs": "theirs\n"})
        ours = self.commit({"crates/a.rs": "ours\n"})
        self.assertEqual(self.merge(head), (1, "crates/a.rs"))
        self.assertEqual(self.git("rev-parse", "HEAD"), ours)

    def test_another_conflict_in_version_bzl_is_real(self) -> None:
        head = self.branch("pr", {"version.bzl": bzl("1.2.3") + "OTHER = 1\n"})
        self.commit({"version.bzl": bzl("1.2.3") + "OTHER = 2\n"})
        self.assertEqual(self.merge(head), (1, "version.bzl"))

    def test_only_a_full_commit_id_is_merged(self) -> None:
        self.branch("pr", {"crates/b.rs": "b\n"})
        self.assertEqual(self.merge("pr")[0], 2)


class Conflicts(Repo):
    def conflicts(self, ours: str, theirs: str) -> tuple[int, str]:
        return self.run_batch("conflicts", "--ours", ours, "--theirs", theirs)

    def test_conflicts_names_the_real_paths_and_prints_clean_without_one(self) -> None:
        head = self.branch("pr", {"crates/a.rs": "theirs\n"})
        self.assertEqual(self.conflicts(self.start, head), (0, "clean"))
        ours = self.commit({"crates/a.rs": "ours\n"})
        self.assertEqual(self.conflicts(ours, head), (1, "crates/a.rs"))
        self.assertEqual(self.git("rev-parse", "HEAD"), ours)
        self.assertEqual(self.git("status", "--porcelain"), "")

    def test_a_version_only_conflict_is_clean(self) -> None:
        head = self.branch("pr", {"version.bzl": bzl("1.2.4")})
        ours = self.commit({"version.bzl": bzl("1.3.0")})
        self.assertEqual(self.conflicts(ours, head), (0, "clean"))


class Crash(Repo):
    """A crash would exit 1, which the loop reads as a "no" about the pull request."""

    def test_a_crash_while_judging_is_refused(self) -> None:
        def boom(*_args: object) -> str:
            raise TypeError("changed_files() takes 2 positional arguments")

        with mock.patch.object(batch, "bump", boom):
            code, out = self.run_batch("bump", "--base", self.start, "--level", "patch")
        self.assertEqual(code, 2)
        self.assertTrue(out.startswith("REFUSED TypeError"), out)

    def test_a_ci_changes_that_does_not_parse_is_refused(self) -> None:
        scripts = self.repo / "scripts" / "ci"
        scripts.mkdir(parents=True)
        (scripts / "ci_changes.py").write_text("def (\n", encoding="utf-8")
        done = subprocess.run(
            [sys.executable, "-B", batch.__file__, "conflicts", "--repo", str(self.repo), "--ours", "HEAD", "--theirs", "HEAD"],
            cwd=self.repo,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(done.returncode, 2, done.stderr)
        self.assertTrue(done.stdout.startswith("REFUSED "), done.stdout)


class PastConflict(Repo):
    def past(self, head: str, *reviewed: str) -> tuple[int, str]:
        asked = [arg for sha in reviewed for arg in ("--reviewed", sha)]
        return self.run_batch("past-conflict", "--main", "main", "--head", head, *asked)

    def resolved(self, ours: str) -> str:
        """The `pr` branch with `main` merged in and the conflict in crates/a.rs resolved."""
        self.git("checkout", "-q", "pr")
        merge = subprocess.run(["git", "merge", ours], cwd=self.repo, capture_output=True, check=False)
        self.assertNotEqual(merge.returncode, 0)
        head = self.commit({"crates/a.rs": "both\n"})
        self.git("checkout", "-q", "main")
        return head

    def test_a_reviewed_head_that_got_past_a_real_conflict_is_named(self) -> None:
        reviewed = self.branch("pr", {"crates/a.rs": "theirs\n"})
        there = self.commit({"crates/a.rs": "ours\n"})
        head = self.resolved(there)
        self.assertEqual(self.past(head, reviewed), (1, f"{reviewed} conflicts with {there}: crates/a.rs"))

    def test_it_is_still_named_after_main_undid_what_conflicted(self) -> None:
        reviewed = self.branch("pr", {"crates/a.rs": "theirs\n"})
        there = self.commit({"crates/a.rs": "ours\n"})
        self.commit({"crates/a.rs": "a\n"})
        self.assertEqual(self.past(reviewed, reviewed), (0, "none"), "not yet past it")
        self.git("checkout", "-q", "pr")
        self.git("merge", "-q", "-m", "m", "main")
        head = self.git("rev-parse", "HEAD")
        self.git("checkout", "-q", "main")
        self.assertEqual(self.past(head, reviewed), (1, f"{reviewed} conflicts with {there}: crates/a.rs"))

    def test_without_one_it_prints_none(self) -> None:
        reviewed = self.branch("pr", {"crates/b.rs": "b\n"})
        self.commit({"crates/c.rs": "c\n"})
        self.assertEqual(self.past(reviewed, reviewed), (0, "none"))

    def test_an_unknown_reviewed_head_is_refused(self) -> None:
        head = self.branch("pr", {"crates/b.rs": "b\n"})
        self.assertEqual(self.past(head, "0" * 40)[0], 2)


class Checkout(unittest.TestCase):
    def test_without_scripts_ci_it_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            done = subprocess.run(
                [sys.executable, "-B", batch.__file__, "conflicts", "--repo", ".", "--ours", "a", "--theirs", "b"],
                cwd=folder, capture_output=True, text=True, check=False,
            )
        self.assertEqual(done.returncode, 2, done.stderr)
        self.assertTrue(done.stdout.startswith("REFUSED "), done.stdout)


if __name__ == "__main__":
    unittest.main()
