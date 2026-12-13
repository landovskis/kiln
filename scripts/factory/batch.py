#!/usr/bin/env python3
"""The software factory's batch of approved pull requests, merged onto one integration branch.

    batch.py conflicts --repo <repo> --ours <rev> --theirs <rev>        `clean`, or the paths in real conflict
    batch.py merge     --repo <worktree> --head <sha> --message <text>  `merged <sha>`, or the paths in real conflict
    batch.py level     --repo <repo> --base <rev> --head <sha> --body-file <file>   the pull request's release level
    batch.py bump      --repo <worktree> --base <rev> --level <level> [--level <level> ...]   the version written
    batch.py past-conflict --repo <repo> --main <rev> --head <sha> --reviewed <sha> [--reviewed <sha> ...]
                       `none`, or the reviewed head and the commit of main in real conflict that the head got past

A conflict is real unless it is the editor's version line alone, in the version files (gate.VERSION_FILES): the one in
Cargo.toml's [package] table, and the cityloom_editor entry's in Cargo.lock. Every conflict `git merge-tree` reports
counts, one it only has a message for too; a kind of message the script does not know is refused. `conflicts` changes
nothing. `merge` takes the head's full commit id alone (a name may have moved since the approval) and merges it into the
checked-out branch with a merge commit, keeping the branch's version where the two sides conflict on it; on a real
conflict it changes nothing. What it commits is `git merge-tree`'s tree with only that line settled, so no hook and no
resolution git remembers (rerere) adds to it. `level` is the level the pull request's `Release:` line names, read as
scripts/check-version.sh reads it, else the one its own version bump since its merge base shows; it fails when two lines
disagree and when product code is at `none`. `bump` raises the version at `<base>`, whatever the checked-out one, by the
highest of the levels (never major) and writes the editor's version line alone: `cargo update -q -p cityloom_editor` is
the caller's. `past-conflict` says whether the pull request at `--head` ever got past a real conflict with main: whether
a head a review read (`--reviewed`, each of them) is in real conflict with any commit main has had since that head left
it, up to the commit of main the head now stands on (its merge base with `--main`), along main's first parents. So the
answer stays after the resolution is reviewed, after later commits and rebases, and when main has since undone what
conflicted. It also says yes for a conflict the head never stood on, when main undid it before the branch moved past it.
It changes nothing.

Exit 0 yes or done; 1 the answer is no (a real conflict, a level that fails, a major bump), printed; 2 refused (an
unknown revision, a dirty worktree, git failing), printed as `REFUSED <why>`. Standard library and git only;
scripts/include/tests/test_factory_batch.py tests it.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

# Importing gate puts scripts/ci on the path.
from gate import VERSION_FILES, Refused  # noqa: E402

import ci_changes  # noqa: E402

LEVELS = ("none", "patch", "minor", "major")  # lowest first
# scripts/check-version.sh's line. Its [[:space:]] is spelled out: Python's \s also takes Unicode's other spaces.
RELEASE_LINE = re.compile(rf"Release: ({'|'.join(LEVELS)})[ \t\r\f\v]*")
VERSION = re.compile(r"(\d+)\.(\d+)\.(\d+)", re.ASCII)
# Where each version file says the editor's version, and nowhere else: the first group is what is before it, the second
# the version. In Cargo.toml it is the [package] table's: no other table's header is crossed to reach a `version`.
TOML_VERSION = re.compile(r'(?m)^(\[package\][ \t]*(?:#.*)?\r?\n(?:(?![ \t]*\[).*\n)*?version = ")([^"\n]*)(?=")')
LOCK_VERSION = re.compile(r'(?m)^(name = "cityloom_editor"\nversion = ")([^"\n]*)(?=")')
VERSION_PATTERNS = dict(zip(VERSION_FILES, (TOML_VERSION, LOCK_VERSION)))
PLACEHOLDER = "-"  # stands for the editor's version on every side of a normalized merge


class No(Exception):
    """The answer is no: say why."""


def _run(
    repo: Path, *args: str, stdin: bytes | None = None, env: dict[str, str] | None = None
) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", *args], cwd=repo, input=stdin, env=None if env is None else {**os.environ, **env}, capture_output=True
    )


def _failed(args: tuple[str, ...], done: subprocess.CompletedProcess[bytes]) -> Refused:
    why = done.stderr.decode("utf-8", "replace").strip() or f"exit {done.returncode}"
    return Refused(f"git {args[0]} fails: {why}")


def _git(repo: Path, *args: str, stdin: bytes | None = None, env: dict[str, str] | None = None) -> bytes:
    done = _run(repo, *args, stdin=stdin, env=env)
    if done.returncode != 0:
        raise _failed(args, done)
    return done.stdout


def _line(repo: Path, *args: str, stdin: bytes | None = None, env: dict[str, str] | None = None) -> str:
    return _git(repo, *args, stdin=stdin, env=env).decode("utf-8").strip()


def _commit(repo: Path, rev: str) -> str:
    """The commit a revision names. `^{commit}` makes git look the object up: a full sha it never fetched is refused."""
    done = _run(repo, "rev-parse", "--verify", "--quiet", "--end-of-options", f"{rev}^{{commit}}")
    if done.returncode != 0:
        raise Refused(f"unknown revision {rev} (not fetched?)")
    return done.stdout.decode("ascii").strip()


def _clean(repo: Path) -> None:
    if _git(repo, "status", "--porcelain", "--untracked-files=normal"):
        raise Refused("the worktree has uncommitted changes: commit or remove them first")


# ---- the trial merge ------------------------------------------------------------------------------------------------


def _editors_version(pattern: re.Pattern[str], text: str) -> re.Match[str] | None:
    """The one place a version file says the editor's version; None when there is none, or more than one."""
    found = list(pattern.finditer(text))
    return found[0] if len(found) == 1 else None


def _with_version(found: re.Match[str], version: str) -> str:
    """The text a version was found in, with this one in its place."""
    return found.string[: found.start(2)] + version + found.string[found.end(2) :]


def _messages(fields: list[str]) -> list[tuple[str, list[str]]]:
    """The message records of `git merge-tree -z` as each one's kind and paths. A record is the number of its paths, the
    paths, the kind and the text; an empty field ends them."""
    records: list[tuple[str, list[str]]] = []
    i = 0
    while i < len(fields) and fields[i]:
        count = int(fields[i]) if fields[i].isdigit() else -1
        end = i + count + 3
        if count < 0 or end > len(fields):
            raise Refused("git merge-tree's messages cannot be read")
        records.append((fields[end - 2], fields[i + 1 : end - 2]))
        i = end
    return records


def _merge_tree(
    repo: Path, ours: str, theirs: str
) -> tuple[str, dict[str, dict[int, tuple[str, str]]], list[tuple[str, list[str]]]]:
    """`git merge-tree`'s merge of two commits: its tree and, when it has conflicts, each unmerged path's stages (1 the
    base, 2 ours, 3 theirs) as mode and blob, and its message records. A conflict may have a record and no stage."""
    args = ("merge-tree", "--write-tree", "-z", ours, theirs)
    done = _run(repo, *args)
    if done.returncode not in (0, 1):  # 1 is a merge with conflicts
        raise _failed(args, done)
    tree, *fields = done.stdout.decode("utf-8", "surrogateescape").split("\0")
    stages: dict[str, dict[int, tuple[str, str]]] = {}
    if done.returncode == 0:
        return tree, stages, []
    if "" not in fields:
        raise Refused("git merge-tree's conflicts cannot be read")
    end = fields.index("")  # the unmerged paths end here, and the messages follow
    for entry in fields[:end]:
        info, path = entry.split("\t", 1)
        mode, blob, stage = info.split(" ")
        stages.setdefault(path, {})[int(stage)] = (mode, blob)
    records = _messages(fields[end + 1 :])
    # git writes some kinds `CONFLICT (…)` and some `CONFLICT(…)`.
    named = [paths for kind, paths in records if kind.startswith("CONFLICT")]
    if not named or not all(named):
        raise Refused("git merge-tree reports a conflict and does not say which files it is about")
    return tree, stages, records


def _resolve_version(repo: Path, path: str, stages: dict[int, tuple[str, str]]) -> bytes | None:
    """A conflicting file merged with the editor's version set aside, then given ours back. None when that is not
    enough: the file is no version file, a side does not have it as a file with that version in one place, or something
    else conflicts."""
    pattern = VERSION_PATTERNS.get(path)
    if pattern is None or sorted(stages) != [1, 2, 3] or not all(m.startswith("100") for m, _ in stages.values()):
        return None
    versions: dict[int, str] = {}
    with tempfile.TemporaryDirectory() as folder:
        sides: dict[int, str] = {}
        for stage, (_, blob) in stages.items():
            text = _git(repo, "cat-file", "blob", blob).decode("utf-8", "surrogateescape")
            found = _editors_version(pattern, text)
            if found is None:
                return None
            versions[stage] = found.group(2)
            side = Path(folder) / str(stage)
            side.write_bytes(_with_version(found, PLACEHOLDER).encode("utf-8", "surrogateescape"))
            sides[stage] = str(side)
        files = (sides[2], sides[1], sides[3])
        args = ("merge-file", "-p", "--diff-algorithm=histogram", *files)  # compared as git's own merge does
        done = _run(repo, *args)
        if done.returncode == 129:  # a git before 2.44 does not know the option
            args = ("merge-file", "-p", *files)
            done = _run(repo, *args)
    if 0 < done.returncode <= 127:  # the number of conflicts
        return None
    if done.returncode != 0:
        raise _failed(args, done)
    found = _editors_version(pattern, done.stdout.decode("utf-8", "surrogateescape"))
    if found is None or found.group(2) != PLACEHOLDER:
        return None
    return _with_version(found, versions[2]).encode("utf-8", "surrogateescape")


def _trial(repo: Path, ours: str, theirs: str) -> tuple[str, dict[str, bytes], list[str]]:
    """The merge of two commits: git's tree, the version files settled beside it, and the paths in real conflict.
    A conflict record is real unless it is about the contents of settled version files alone."""
    tree, stages, records = _merge_tree(repo, ours, theirs)
    settled: dict[str, bytes] = {}
    real: set[str] = set()
    for path, sides in stages.items():
        text = _resolve_version(repo, path, sides)
        if text is None:
            real.add(path)
        else:
            settled[path] = text
    for kind, paths in records:
        if kind == "Auto-merging":
            continue
        if not kind.startswith("CONFLICT"):
            raise Refused(f"git merge-tree has a kind of message the script does not know: {kind}")
        if kind != "CONFLICT (contents)" or not all(path in settled for path in paths):
            real.update(paths)
    return tree, settled, sorted(real)


def conflicts(repo: Path, ours: str, theirs: str) -> list[str]:
    """The paths in real conflict between two revisions, sorted; none when they merge. Changes nothing."""
    return _trial(repo, _commit(repo, ours), _commit(repo, theirs))[2]


def _with_files(repo: Path, tree: str, files: dict[str, bytes]) -> str:
    """The tree with these files' contents, built in an index of its own."""
    if not files:
        return tree
    with tempfile.TemporaryDirectory() as folder:
        index = {"GIT_INDEX_FILE": str(Path(folder) / "index")}
        _git(repo, "read-tree", tree, env=index)
        for path, content in files.items():
            mode = _line(repo, "ls-tree", tree, "--", path).split(" ", 1)[0]  # the merged mode
            blob = _line(repo, "hash-object", "-w", "--stdin", stdin=content)
            _git(repo, "update-index", "--cacheinfo", f"{mode},{blob},{path}", env=index)
        return _line(repo, "write-tree", env=index)


def merge(repo: Path, head: str, message: str) -> list[str]:
    """Merges `head`, a full commit id, into the checked-out branch with a merge commit whose second parent is `head`.
    Returns the paths in real conflict, having changed nothing; none once merged (a head the branch already has adds no
    commit)."""
    _clean(repo)
    ours, theirs = _commit(repo, "HEAD"), _commit(repo, head)
    # Only the commit's own full id reads back as itself: a name (a branch, FETCH_HEAD) may point at commits pushed
    # since the approval, a short id is not what was approved, and a tag object's id is not a commit's.
    if theirs != head.lower():
        raise Refused(f"the head to merge must be the approved full commit id, not {head}")
    ancestry = ("merge-base", "--is-ancestor", theirs, ours)
    done = _run(repo, *ancestry)
    if done.returncode == 0:
        return []
    if done.returncode != 1:
        raise _failed(ancestry, done)
    tree, settled, real = _trial(repo, ours, theirs)
    if real:
        return real
    commit = _line(
        repo, "commit-tree", _with_files(repo, tree, settled), "-p", ours, "-p", theirs, "-F", "-",
        stdin=message.encode("utf-8"),
    )
    # Moves the branch and the files together, or neither.
    _git(repo, "merge", "--ff-only", "--quiet", commit)
    return []


def past_conflict(repo: Path, main: str, head: str, reviewed: list[str]) -> str | None:
    """The first reviewed head, and commit of main's first parents between where it left main and the commit of main
    that `head` stands on, in real conflict, with the paths; None when there is none. Changes nothing."""
    onto = _line(repo, "merge-base", _commit(repo, head), _commit(repo, main))
    commits = {sha: _commit(repo, sha) for sha in reviewed}  # all of them, before any answer
    for sha in sorted(set(commits.values())):
        left = _line(repo, "merge-base", sha, onto)
        for there in _line(repo, "rev-list", "--first-parent", "--reverse", onto, f"^{left}").split():
            paths = conflicts(repo, there, sha)
            if paths:
                return f"{sha} conflicts with {there}: {' '.join(paths)}"
    return None


# ---- the release level and the version ------------------------------------------------------------------------------


def _parts(version: str) -> tuple[int, int, int]:
    found = VERSION.fullmatch(version)
    if found is None:
        raise Refused(f"version '{version}' is not MAJOR.MINOR.PATCH")
    major, minor, patch = (int(number) for number in found.groups())
    return major, minor, patch


def _package_version(text: str, where: str) -> re.Match[str]:
    """The editor's version line in its Cargo.toml; refused when the [package] table has none."""
    found = _editors_version(TOML_VERSION, text)
    if found is None:
        raise Refused(f"{where} has no single version in its [package] table")
    return found


def _version_at(repo: Path, commit: str) -> str:
    toml = _git(repo, "show", f"{commit}:{ci_changes.EDITOR_TOML}").decode("utf-8")
    return _package_version(toml, f"{ci_changes.EDITOR_TOML} at {commit[:12]}").group(2)


def _stated_level(body: str) -> str | None:
    """The level of the description's `Release:` lines; None without one."""
    # Split on line feeds only, as sed does: `splitlines` also ends a line at a lone carriage return.
    found = sorted({m.group(1) for m in map(RELEASE_LINE.fullmatch, body.split("\n")) if m})
    if len(found) > 1:
        raise No(f"the description has Release: lines with different levels: {' '.join(found)}")
    return found[0] if found else None


def _bumped_level(repo: Path, before: str, after: str) -> str:
    """The level of the version's change between two commits."""
    old_version, new_version = _version_at(repo, before), _version_at(repo, after)
    old, new = _parts(old_version), _parts(new_version)
    if new < old:
        raise No(f"the version goes down, from {old_version} to {new_version}")
    for level, was, now in zip(("major", "minor", "patch"), old, new):
        if was != now:
            return level
    return "none"


def _is_product_code(files: list[str]) -> bool:
    """Whether CI asks a version of a change to these files (`ci_changes.select`; it asks one of no files at all)."""
    rules = json.loads((ci_changes.ROOT / "scripts" / "ci" / "spec-map.json").read_text(encoding="utf-8"))
    return bool(files) and ci_changes.select(rules, [], files, {}, dependents={}).version


def level(repo: Path, base: str, head: str, body: str) -> str:
    """The release level of the pull request from `head` into `base` whose description is `body`."""
    tip = _commit(repo, head)
    start = _line(repo, "merge-base", _commit(repo, base), tip)
    asked = _stated_level(body) or _bumped_level(repo, start, tip)
    if asked == "none":
        files = ci_changes.changed_files(start, tip, repo)
        if files is None:
            raise Refused(f"git cannot list what changed from {start[:12]} to {tip[:12]}")
        if _is_product_code(files):
            raise No("the release level is none for a change with product code: it needs a Release: line with a level")
    return asked


def next_version(base: str, levels: list[str]) -> str:
    """The version after `base` for the highest of the levels; `base` itself when none of them asks for one."""
    unknown = [asked for asked in levels if asked not in LEVELS]
    if unknown:
        raise Refused(f"unknown release level: {', '.join(unknown)}")
    major, minor, patch = _parts(base)
    highest = max(levels, key=LEVELS.index, default="none")
    if highest == "major":
        raise No("a major release is not made by a batch: hand its pull request back")
    if highest == "minor":
        return f"{major}.{minor + 1}.0"
    if highest == "patch":
        return f"{major}.{minor}.{patch + 1}"
    return base


def bump(repo: Path, base: str, levels: list[str]) -> str:
    """Writes into the editor's version line the version `levels` make of the one at `base`, and returns it."""
    _clean(repo)
    version = next_version(_version_at(repo, _commit(repo, base)), levels)
    path = Path(repo) / ci_changes.EDITOR_TOML
    text = path.read_bytes().decode("utf-8")
    found = _package_version(text, ci_changes.EDITOR_TOML)
    path.write_bytes(_with_version(found, version).encode("utf-8"))
    return version


# ---- the command line -----------------------------------------------------------------------------------------------


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)

    def command(name: str, *options: str) -> argparse.ArgumentParser:
        added = commands.add_parser(name)
        for option in ("--repo", *options):
            added.add_argument(option, required=True)
        return added

    command("conflicts", "--ours", "--theirs")
    command("merge", "--head", "--message")
    command("level", "--base", "--head", "--body-file")
    command("bump", "--base").add_argument("--level", action="append", required=True, choices=LEVELS)
    command("past-conflict", "--main", "--head").add_argument("--reviewed", action="append", required=True)
    return parser


def main(argv: list[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    try:
        repo = Path(args.repo)
        if args.command == "conflicts":
            paths = conflicts(repo, args.ours, args.theirs)
            print("\n".join(paths) or "clean")
            return 1 if paths else 0
        if args.command == "merge":
            paths = merge(repo, args.head, args.message)
            print("\n".join(paths) or f"merged {_commit(repo, 'HEAD')}")
            return 1 if paths else 0
        if args.command == "past-conflict":
            found = past_conflict(repo, args.main, args.head, args.reviewed)
            print(found or "none")
            return 1 if found else 0
        if args.command == "level":
            # Bytes: reading as text would make a lone carriage return end a line.
            body = Path(args.body_file).read_bytes().decode("utf-8")
            print(level(repo, args.base, args.head, body))
        else:
            print(bump(repo, args.base, args.level))
        return 0
    except No as why:
        print(why)
        return 1
    # A crash would exit 1, which reads as a "no": what cannot be judged is refused.
    except (Refused, OSError, ValueError) as why:
        print(f"REFUSED {why}")
        return 2


if __name__ == "__main__":
    sys.exit(main())
