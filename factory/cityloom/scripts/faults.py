#!/usr/bin/env python3
"""The faults of the software factory's tests flow (CLM-100).

An issue that asks only for tests of working code cannot show its tests failing first, so the tests gate
(`gate.py tests`) proves each new test another way: it puts a fault into the code the plan names, runs the new tests,
and takes the fault back. This module makes those faults from the plan's `## Faults` block:

- **rust**: the faults `cargo-mutants` lists for a named function (`cargo mutants --list --json`, run in a stub
  workspace, see `mutants_stub.py`), each the span it gives replaced by its replacement. Its diffs are not patches, so
  they are not used.
- **ftl**: a Fluent message removed, one of its placeables removed, or one of its variables renamed.

Markup and CSS faults are not made: the flow cannot prove those kinds yet, and a plan that names them is a `SpecError`.

A fault is one span of one file replaced, applied with `applied`, which puts the file back byte for byte whatever
happens. Rust's text is read by `rust_text`. Standard library only.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, Dict, Iterator, List, Optional, Tuple

import mutants_stub
from rust_text import code_mask, is_test_cfg, test_items  # noqa: F401  (the last two are part of this module's reading of Rust)

KINDS = ("rust", "ftl")
LIST_TIMEOUT = 5 * 60  # `cargo mutants --list` is killed after this many seconds
_UNPROVABLE = ("markup", "css")


class SpecError(Exception):
    """A plan's faults name something that is not there, or yield no fault."""


@dataclass(frozen=True)
class Fault:
    kind: str
    file: str
    entry: str  # the named function, message or declaration it comes from
    what: str  # what it changes, in words
    start: int  # the span of the file's text it replaces, in characters
    end: int
    replacement: str
    package: str = ""  # rust: the crate cargo-mutants names
    digest: str = ""  # the file's text it was made from

    @property
    def name(self) -> str:
        return f"{self.file}: {self.what}"


@dataclass(frozen=True)
class Entry:
    """One named thing of the spec: a function, a message or a declaration. The limits count these."""

    kind: str
    file: str
    name: str
    data: Dict = field(default_factory=dict, compare=False, hash=False)


def _digest(text: str) -> str:
    return hashlib.sha1(text.encode("utf-8")).hexdigest()


def read_text(path: Path) -> str:
    """A file's text with its line ends as they are, so offsets and the text put back are exact."""
    with open(path, encoding="utf-8", newline="") as f:
        return f.read()


def _squash(text: str) -> str:
    return re.sub(r"\s+", " ", text).strip()


# ---- the spec -------------------------------------------------------------------------------------------------------

_KEYS = {
    "rust": ({"file", "functions"}, set()),
    "ftl": ({"file", "messages"}, set()),
}
# What `file` may be: a source file under crates/, in plain characters. The plan is a model's text, and the plan's check reads
# the file on the host. plan_check.rs has the same rule (`fault_file_ok`); testdata/fault_files.json holds both to it.
_ENDS = {"rust": ".rs", "ftl": ".ftl"}
_FILE = re.compile(r"crates(/(?!\.\.?(/|\Z))[A-Za-z0-9_.-]+)+")
_FILE_LENGTH = 200


def _file_ok(kind: str, file: object) -> bool:
    return isinstance(file, str) and len(file) <= _FILE_LENGTH and file.endswith(_ENDS[kind]) and _FILE.fullmatch(file) is not None


def _shown(text: object) -> str:
    """A planner's text shown in a problem, plain and cut (plan_check.rs's `shown_name`)."""
    plain = re.sub(r"[^A-Za-z0-9_.-]", "_", str(text))
    return plain if len(plain) <= 40 else plain[:40] + "..."


_FENCE = re.compile(r"```json\s*\n(.*?)\n```", re.S)


def read_spec(text: str) -> dict:
    """The faults of a plan: its `## Faults` block's JSON, or the JSON itself. Raises SpecError on a malformed one."""
    if "## Faults" in text:
        section = text.split("## Faults", 1)[1].split("\n## ", 1)[0]
        fence = _FENCE.search(section)
        if not fence:
            raise SpecError("the plan's ## Faults has no ```json block")
        text = fence.group(1)
    try:
        spec = json.loads(text)
    except ValueError as why:
        raise SpecError(f"the faults are not JSON: {why}") from None
    if not isinstance(spec, dict):
        raise SpecError("the faults are not a JSON object")
    for kind, items in spec.items():
        if kind in _UNPROVABLE:
            raise SpecError(f"`{kind}` faults: the flow cannot prove that kind yet")
        if kind not in KINDS:
            raise SpecError(f"unknown kind `{kind}` (one of {', '.join(KINDS)})")
        if not isinstance(items, list):
            raise SpecError(f"`{kind}` is not a list")
        required, optional = _KEYS[kind]
        for item in items:
            if not isinstance(item, dict):
                raise SpecError(f"an entry of `{kind}` is not an object")
            for key in sorted(set(item) - required - optional):
                raise SpecError(f"{kind}: unknown key `{key}`")
            for key in sorted(required - set(item)):
                raise SpecError(f"{kind}: an entry has no `{key}`")
            if not _file_ok(kind, item["file"]):
                raise SpecError(f"{kind}: a file must be a path under crates/ that ends in {_ENDS[kind]}, not {_shown(item['file'])}")
            for key in ("functions", "messages"):
                if key in item and (
                    not isinstance(item[key], list) or not item[key] or not all(isinstance(n, str) and n for n in item[key])
                ):
                    raise SpecError(f"{kind}: `{key}` must be a list of names, not empty")
    if not any(spec.get(kind) for kind in KINDS):
        raise SpecError("the faults names nothing to fault")
    return spec


def entries(spec: dict) -> List[Entry]:
    """Each named function, message and declaration of a spec, in the plan's order (a message `*` stays one)."""
    found = []
    for kind in KINDS:
        for item in spec.get(kind, []):
            for name in item["functions" if kind == "rust" else "messages"]:
                found.append(Entry(kind, item["file"], name, item))
    return found


# ---- Rust's text ----------------------------------------------------------------------------------------------------


_MESSAGE = re.compile(r"^([A-Za-z][\w-]*)[ \t]*=", re.M)
_VARIABLE = re.compile(r"\$([A-Za-z][\w-]*)")


def _ftl_blocks(src: str) -> Dict[str, Tuple[int, int]]:
    """Each message's span: its first line to the end of its last indented line, with that line's end."""
    lines = src.splitlines(keepends=True)
    offsets, at = [], 0
    for line in lines:
        offsets.append(at)
        at += len(line)
    blocks: Dict[str, Tuple[int, int]] = {}
    for k, line in enumerate(lines):
        found = _MESSAGE.match(line)
        if not found:
            continue
        last = k
        for j in range(k + 1, len(lines)):
            if lines[j].strip() == "":
                continue
            if lines[j][0] in " \t":
                last = j
            else:
                break
        blocks.setdefault(found.group(1), (offsets[k], offsets[last] + len(lines[last])))
    return blocks


def ftl_messages(src: str) -> List[str]:
    return list(_ftl_blocks(src))


def _placeables(text: str) -> List[Tuple[int, int]]:
    found, depth, start, i = [], 0, 0, 0
    while i < len(text):
        ch = text[i]
        if ch == '"' and depth > 0:
            j = i + 1
            while j < len(text) and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            i = j + 1
            continue
        if ch == "{":
            if depth == 0:
                start = i
            depth += 1
        elif ch == "}" and depth > 0:
            depth -= 1
            if depth == 0:
                found.append((start, i + 1))
        i += 1
    return found


def ftl_faults(src: str, message: str, file: str = "") -> List[Fault]:
    """The faults of one Fluent message: the message removed, each of its placeables removed, each of its variables
    renamed wherever the message uses it."""
    blocks = _ftl_blocks(src)
    if message not in blocks:
        raise SpecError(f"no message `{message}`")
    start, end = blocks[message]
    text, digest = src[start:end], _digest(src)
    made = [Fault("ftl", file, message, f"remove the message {message}", start, end, "", digest=digest)]
    value = text.index("=") + 1
    for a, b in _placeables(text[value:]):
        placeable = text[value + a : value + b]
        shown = _squash(placeable)
        if "->" in shown:
            shown = shown.split("->", 1)[0] + "-> … }"
        made.append(
            Fault(
                "ftl", file, message, f"remove the placeable {shown} of {message}", start + value + a, start + value + b, "", digest=digest
            )
        )
    names: List[str] = []
    for found in _VARIABLE.finditer(text[value:]):
        if found.group(1) not in names:
            names.append(found.group(1))
    for name in names:
        renamed = re.sub(r"\$" + re.escape(name) + r"(?![\w-])", f"${name}-mutant", text)
        made.append(Fault("ftl", file, message, f"rename the variable ${name} of {message}", start, end, renamed, digest=digest))
    return made


# ---- CSS ------------------------------------------------------------------------------------------------------------


def _offset(lines: List[int], line: int, column: int) -> int:
    return lines[line - 1] + column - 1


def rust_faults(listing: List[dict], src: str, file: str, function: str) -> List[Fault]:
    """The faults cargo-mutants lists for one function (named as it prints it) of one file."""
    starts, at = [], 0
    for line in src.split("\n"):
        starts.append(at)
        at += len(line) + 1
    mask = code_mask(src)
    tests = test_items(src, mask)  # cargo-mutants may list items built only for tests; no product code is in them
    digest, made = _digest(src), []
    for mutant in listing:
        if mutant.get("file") != file or (mutant.get("function") or {}).get("function_name") != function:
            continue
        span = mutant["span"]
        a = _offset(starts, span["start"]["line"], span["start"]["column"])
        b = _offset(starts, span["end"]["line"], span["end"]["column"])
        if any(x <= a < y for x, y in tests):
            continue
        what = mutant["name"].split(": ", 1)[1] if ": " in mutant["name"] else mutant["name"]
        made.append(Fault("rust", file, function, what, a, b, mutant["replacement"], mutant.get("package", ""), digest))
    if not made:
        last = re.sub(r"^.*::", "", function)
        if not any(
            mask[m.start()] and not any(x <= m.start() < y for x, y in tests)
            for m in re.finditer(r"\bfn\s+" + re.escape(last) + r"\b", src)
        ):
            raise SpecError(f"no function `{function}`")
        raise SpecError(f"cargo-mutants lists no fault for `{function}` (name it as `cargo mutants --list` prints it)")
    return made


# ---- a whole spec ---------------------------------------------------------------------------------------------------

Lister = Callable[[List[str]], List[dict]]


def lister(repo: Path, scratch: Path, env: Optional[Dict[str, str]] = None) -> Lister:
    """A lister that runs `cargo mutants --list --json --file <f>…` in a stub workspace of `repo` written in `scratch`
    (see `mutants_stub`), once, when first called, with `env` added to the environment. Its faults name files as `repo`
    does. It raises what the run does: `FileNotFoundError` for no cargo, `subprocess.TimeoutExpired` after
    `LIST_TIMEOUT` seconds, `ValueError` for output that is not JSON (and for a stub that cannot be written)."""
    root: List[Path] = []

    def list_faults(files: List[str]) -> List[dict]:
        if not root:
            root.append(mutants_stub.write(repo, scratch))
        cmd = ["cargo", "mutants", "--list", "--json"]
        for file in files:
            cmd += ["--file", file]
        done = subprocess.run(cmd, cwd=root[0], capture_output=True, text=True, env=dict(os.environ, **(env or {})), timeout=LIST_TIMEOUT)
        if done.returncode != 0:
            raise SpecError(f"cargo mutants --list failed: {done.stderr.strip()[-2000:]}")
        return json.loads(done.stdout)

    return list_faults


def _inside(repo: Path, file: str) -> bool:
    """Whether the file, its links followed, is in the repository. `read_spec` refuses a path that climbs out; a link in the
    checkout can still lead out."""
    return (repo / file).resolve().is_relative_to(repo.resolve())


def make(repo: Path, spec: dict, lister: Lister) -> Tuple[List[Tuple[Entry, List[Fault]]], List[str]]:
    """Every entry's faults, made from the files of `repo`, and the problems of the entries that yield none.
    `lister` gives cargo-mutants' listing for the Rust files (called once, only when there are any)."""
    made: List[Tuple[Entry, List[Fault]]] = []
    problems: List[str] = []
    texts: Dict[str, Optional[str]] = {}

    def text(path: str) -> Optional[str]:
        if path not in texts:
            full = repo / path
            texts[path] = read_text(full) if _inside(repo, path) and full.is_file() else None
        return texts[path]

    rust_files = sorted({e.file for e in entries(spec) if e.kind == "rust" and text(e.file) is not None})
    listing = lister(rust_files) if rust_files else []
    missing = set()
    for entry in entries(spec):
        src = text(entry.file)
        if src is None:
            if (entry.kind, entry.file) not in missing:
                if _inside(repo, entry.file):
                    problems.append(f"{entry.kind} {entry.file}: the file does not exist")
                else:
                    problems.append(f"{entry.kind} {_shown(entry.file)}: the file is outside the repository")
                missing.add((entry.kind, entry.file))
            continue
        names = ftl_messages(src) if entry.kind == "ftl" and entry.name == "*" else [entry.name]
        for name in names:
            try:
                if entry.kind == "rust":
                    found = rust_faults(listing, src, entry.file, name)
                else:
                    found = ftl_faults(src, name, entry.file)
            except SpecError as why:
                problems.append(f"{entry.kind} {entry.file}: {why}")
                continue
            if not found:
                problems.append(f"{entry.kind} {entry.file}: `{name}` yields no fault")
                continue
            made.append((Entry(entry.kind, entry.file, name, entry.data), found))
    return made, problems


def take(groups: List[List[Fault]], limit: int) -> List[Fault]:
    """Up to `limit` faults, taken in turn: one from each entry, in the plan's order, then the next of each."""
    chosen, k = [], 0
    while len(chosen) < limit and any(k < len(g) for g in groups):
        for group in groups:
            if k < len(group) and len(chosen) < limit:
                chosen.append(group[k])
        k += 1
    return chosen


@contextmanager
def applied(repo: Path, fault: Fault) -> Iterator[None]:
    """The fault in its file while the block runs; the file put back byte for byte after, whatever happens."""
    if not _inside(repo, fault.file):
        raise SpecError(f"{_shown(fault.file)} is outside the repository")
    path = repo / fault.file
    original = path.read_bytes()
    text = read_text(path)
    if fault.digest and _digest(text) != fault.digest:
        raise SpecError(f"{fault.file} changed since the faults were made")
    try:
        # Inside the `try`: a signal that lands as the file is written still has it put back.
        path.write_bytes((text[: fault.start] + fault.replacement + text[fault.end :]).encode("utf-8"))
        yield
    finally:
        path.write_bytes(original)
        if path.read_bytes() != original:
            raise SpecError(f"{fault.file} could not be put back as it was")
