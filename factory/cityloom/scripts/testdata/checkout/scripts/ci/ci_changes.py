#!/usr/bin/env python3
"""Decides what CI runs for a change (`.github/workflows/presubmit.yml`'s `changes` job).

    scripts/ci/ci_changes.py --event pull_request --base <sha> [--head HEAD]

Reads the files the change touches (git diff base..head) and the rules in scripts/ci/spec-map.json, prints what it
decided and, when GITHUB_OUTPUT is set, writes the job's outputs:

    rust       true when the change touches something Rust reads, such as a crate, web/ or a workflow; Bazel's cache then
               says what to build and test
    wasm       the same: the wasm32 type-check
    version    true unless every file is documentation or CI configuration (CI_CONFIGURATION): the version must be raised
    browser    true when some browser tier runs (the shared build of the wasm and the server)
    ui         true when the UI tier has a spec to run (tests/e2e/tiers.json): presubmit then runs the tier's smoke tests
    integration   the same for the integration tier (the server and a Postgres)
    e2e        true when the E2E tier runs (`just e2e-archive`: the unpacked archive and the delivery specs)
    e2e_specs  its Playwright arguments ("" runs every spec of the tier)
    deploy     push only: true when a file the site is built from (DEPLOY_INPUTS) changed since --base, which
               postsubmit.yml sets to the last deployed commit; also true when that base is not known or not behind HEAD.
               A Rust file whose only change is inside #[cfg(test)] items is not a change (outside_tests); one it
               cannot read is.

Only a pull request is narrowed. postsubmit.yml, which checks main, runs every spec and does not call this. Anything
doubtful runs every spec too: no files, a base that is not there, a file no rule names. A version bump alone
(the VERSION of version.bzl) is not a change to that file.

Standard library only.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from collections.abc import Iterator
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
VERSION_FILE = "version.bzl"  # where the product's version is
TIERS = ("ui", "integration", "e2e")  # the tiers of tests/e2e/tiers.json, and the CI job of each
CLAUDE_FILES = ".claude/**"
CI_SCRIPTS = "scripts/ci/**"
# CI configuration and its tooling: they change nothing the pages show, so they need no version bump (they still run
# every test).
CI_CONFIGURATION = (
    ".github/**",
    "renovate.json",
    CI_SCRIPTS,
    "scripts/check-version.sh",
    "scripts/test_check_version.py",
    "scripts/batch.py",
    "scripts/test_batch.py",
    "scripts/app_token.py",
    "scripts/test_app_token.py",
    CLAUDE_FILES,
)
# What no Rust crate reads: a change to only these leaves the crates' tests as they were. Anything else outside crates/
# (web/, tests/e2e/fixtures, third_party/, the justfile, the workflows) runs them: the tests include_str! the pages, read
# the fixtures and are built by those files. So does BAZEL_COMMANDS, which holds the commands of those checks.
RUST_NEUTRAL = ("tests/e2e/tests/**", "website/**", CI_SCRIPTS, CLAUDE_FILES)
BAZEL_COMMANDS = "scripts/ci/bazel.sh"
# What `just deploy` and postsubmit.yml's deploy jobs build the site from (scripts/deploy*.sh, scripts/build.sh, the tile
# cache's key): a push to main that changes one of these since the last deploy deploys; any other does not.
DEPLOY_INPUTS = (
    "crates/**",  # every crate is served: the server links cityloom_streetmodel_builder, and the wasm is built from the rest
    "web/**",
    "deploy/**",
    "cities/**",
    "regions/**",
    # What Bazel builds with: the dependencies, the Rust release, the flags and the targets.
    "MODULE.bazel*",
    "**/BUILD.bazel",
    "bazel/**",
    "third_party/**",
    "version.bzl",
    ".bazelrc",
    ".bazelversion",
    ".github/actions/bazel/**",  # the Bazel setup of the deploy's build
    "package.json",
    "package-lock.json",
    "justfile",
    "scripts/build.sh",
    "scripts/deploy.sh",
    "scripts/deploy-build.sh",
    "scripts/deploy-tiles.sh",
    "scripts/deploy-upload.sh",
    "scripts/retry.sh",
    "scripts/check-no-fake.sh",
    "scripts/precompress.mjs",
    ".github/workflows/postsubmit.yml",  # the deploy jobs' own steps
)
# Inside a folder of DEPLOY_INPUTS, and not served: the tests, the guards, the notes.
CARVED_OUT = (
    "**/tests.rs",
    "crates/*/tests/**",
    "crates/cycling/*/tests/**",
    "crates/streets/*/tests/**",
    "crates/transit/*/tests/**",
    # The editor's guards and what they read, test-only as they are.
    "crates/cityloom_editor/src/*_guard.rs",
    "crates/cityloom_editor/src/guard_sources.rs",
    "**/*.md",
    "deploy/temporal/**",  # the Temporal server's image, deployed by hand (`just deploy-temporal`)
)
# Everything else git tracks. A new kind of
# file is put on one side by the pull request that adds it.
NOT_SERVED = (
    "tests/**",
    "website/**",
    "docs/**",
    "LICENSE*",
    "*.md",
    CLAUDE_FILES,
    ".impeccable/**",
    ".kiln/**",  # Kiln's hooks, run on the maintainer's machine
    ".github/workflows/images.yml",
    ".github/actions/browser-tests/**",
    ".github/ISSUE_TEMPLATE/**",
    ".github/dependabot.yml",
    "renovate.json",
    ".github/issue-flow.json",
    ".github/issue-labeler.yml",
    ".github/labels.yml",
    ".github/workflows/presubmit.yml",
    ".github/workflows/docs.yml",
    ".github/workflows/sonar.yml",
    ".github/workflows/codeql.yml",
    ".github/workflows/labels.yml",
    ".github/workflows/issue-labels.yml",
    CI_SCRIPTS,
    "scripts/e2e-archive.sh",
    "scripts/check-version.sh",
    "scripts/test_check_version.py",
    "scripts/batch.py",
    "scripts/test_batch.py",
    "scripts/app_token.py",
    "scripts/test_app_token.py",
    "scripts/pin-server.sh",
    "scripts/temporal-image-test.sh",
    "sonar-project.properties",
    "rustfmt.toml",
    ".prettierrc.json",
    ".prettierignore",
    ".gitignore",
    ".env.example",
    ".bazelignore",
)


def glob(pattern: str, path: str) -> bool:
    """`**` crosses folders (`**/` may be empty), `*` and `?` stay inside one."""
    out, i = "", 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            out += "(?:.*/)?"
            i += 3
        elif pattern.startswith("**", i):
            out += ".*"
            i += 2
        elif pattern[i] == "*":
            out += "[^/]*"
            i += 1
        elif pattern[i] == "?":
            out += "[^/]"
            i += 1
        else:
            out += re.escape(pattern[i])
            i += 1
    return re.fullmatch(out, path) is not None


def rule_for(rules: dict, path: str) -> dict | None:
    return next((r for r in rules["rules"] if any(glob(p, path) for p in r["paths"])), None)


def matched(rules: dict, path: str) -> bool:
    return rule_for(rules, path) is not None


def is_docs(rules: dict, path: str) -> bool:
    rule = rule_for(rules, path)
    return rule is not None and bool(rule.get("docs"))


@dataclass
class Selection:
    docs_only: bool = False
    version: bool = True
    all: bool = False
    rust_read: bool = True  # whether some changed file is one Rust reads
    specs: list[str] = field(default_factory=list)
    tiers: dict = field(default_factory=dict)  # tests/e2e/tiers.json

    @property
    def rust(self) -> bool:
        return not self.docs_only and self.rust_read

    @property
    def wasm(self) -> bool:
        return self.rust

    def runs(self, tier: str) -> bool:
        """Whether the tier has a spec to run (every one on main and for a change nobody can narrow)."""
        return not self.docs_only and (self.all or bool(set(self.tiers[tier]) & set(self.specs)))

    @property
    def ui(self) -> bool:
        return self.runs("ui")

    @property
    def integration(self) -> bool:
        return self.runs("integration")

    @property
    def e2e(self) -> bool:
        return self.runs("e2e")

    @property
    def browser(self) -> bool:
        return any(self.runs(t) for t in TIERS)

    def spec_args(self, tier: str) -> str:
        """The Playwright arguments for one tier: "" runs all of it, else the changed specs it owns."""
        if self.all:
            return ""
        chosen = set(self.tiers[tier]) & set(self.specs)
        if tier == "e2e" and "archive" in chosen:
            chosen |= set(self.tiers["archive_also"])  # the archive spec's change is judged by what the pages do over it
        return " ".join(f"tests/{s}.spec.ts" for s in sorted(chosen))


def specs_for(rules: dict, every_spec: list[str], f: str) -> set[str] | None:
    """The specs one changed file asks for; None when it asks for every spec."""
    specs = rule_for(rules, f)["specs"]
    if specs == "all":
        return None
    if specs == "self":
        name = Path(f).name[: -len(".spec.ts")]
        return {name} if name in every_spec else set()
    chosen: set[str] = set()
    if specs != "none":
        for s in specs:
            chosen.update(rules["groups"][s[1:]] if s.startswith("@") else [s])
    return chosen


def asked_specs(rules: dict, every_spec: list[str], f: str) -> set[str] | None:
    """What select() takes one changed file to ask for: None is every spec, as for a file no rule names; a
    documentation file asks for none."""
    if rule_for(rules, f) is None:
        return None
    return set() if is_docs(rules, f) else specs_for(rules, every_spec, f)


def rust_reads(rules: dict, f: str) -> bool:
    return f == BAZEL_COMMANDS or not (is_docs(rules, f) or any(glob(p, f) for p in RUST_NEUTRAL))


def select(
    rules: dict,
    every_spec: list[str],
    files: list[str],
    tiers: dict,
    empty_means_none: bool = False,
) -> Selection:
    if not files:
        return Selection(all=not empty_means_none, tiers=tiers)
    docs = sum(is_docs(rules, f) for f in files)
    no_version = sum(is_docs(rules, f) or any(glob(p, f) for p in CI_CONFIGURATION) for f in files)
    asked = [asked_specs(rules, every_spec, f) for f in files]
    everything = None in asked
    chosen: set[str] = set().union(*(specs for specs in asked if specs is not None))
    return Selection(
        docs_only=docs == len(files),
        version=no_version < len(files),
        all=everything,
        rust_read=any(rust_reads(rules, f) for f in files),
        specs=sorted(every_spec if everything else chosen),
        tiers=tiers,
    )


def normalize_version(text: str) -> str:
    return re.sub(r'(?m)^VERSION = ".*"$', 'VERSION = "-"', text, count=1)


REVISION = re.compile(r"[0-9a-fA-F]{7,64}|HEAD")


def git(*args: str, repo: Path | None = None) -> str:
    return subprocess.run(["git", *args], cwd=repo or ROOT, check=True, capture_output=True, text=True).stdout


def changed_files(base: str, head: str, repo: Path | None = None) -> list[str] | None:
    """The files that differ in `repo` (this one by default), a bare version bump left out; None when the base is not
    known."""
    if not base or set(base) == {"0"}:
        return None
    if not (REVISION.fullmatch(base) and REVISION.fullmatch(head)):
        return None  # only a commit id or HEAD goes to git
    try:
        diff = git("diff", "--name-only", "--no-renames", base, head, "--", repo=repo)
        files = [f for f in diff.splitlines() if f]
        # Listed at both ends: a version.bzl added or removed is a change, and `git show` fails where it is not there.
        if VERSION_FILE in files and all(git("ls-tree", rev, "--", VERSION_FILE, repo=repo) for rev in (base, head)):
            old, new = (git("show", f"{rev}:{VERSION_FILE}", repo=repo) for rev in (base, head))
            if normalize_version(old) == normalize_version(new):
                files.remove(VERSION_FILE)
        return files
    except subprocess.CalledProcessError:
        return None


def served(path: str) -> bool:
    """Whether the deployed site is built from this file."""
    return any(glob(p, path) for p in DEPLOY_INPUTS) and not any(glob(p, path) for p in CARVED_OUT)


# Rust's tokens, as far as telling code from #[cfg(test)] items needs: whitespace and comments are not tokens, a string
# or char is one token whatever it holds, and an operator of several characters is one token (so `- >` is not `->`).
OPERATORS = sorted(
    "<<= >>= ... ..= :: -> => == != <= >= && || += -= *= /= %= ^= &= |= << >> ..".split(), key=len, reverse=True
)
RAW_STRING_START = re.compile(r"[bc]?r(#*)\"")
STRING = re.compile(r"[bc]?\"(?:[^\"\\]|\\.)*\"", re.DOTALL)
CHAR = re.compile(r"b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]{1,6}\}|.)|[^'\\\n])'")
LIFETIME = re.compile(r"'(?:r#)?[^\W\d]\w*")
WORD = re.compile(r"(?:r#)?\w+")  # identifiers, keywords and numbers (a number's parts may split; both sides alike)
MARK = ["#", "[", "cfg", "(", "test", ")", "]"]  # exactly #[cfg(test)]: the code that only the test targets build
PAIRS = {")": "(", "]": "[", "}": "{"}
ANGLES = {"<": 1, ">": -1, ">>": -2}  # how each changes the depth of generics


def comment_end(text: str, i: int) -> int | None:
    """Where the comment that starts at i ends; None when a block comment (which may hold others) does not."""
    if text.startswith("//", i):
        end = text.find("\n", i)
        return len(text) if end < 0 else end + 1
    depth, i = 1, i + 2
    while depth:
        if i >= len(text):
            return None
        if text.startswith("/*", i):
            depth, i = depth + 1, i + 2
        elif text.startswith("*/", i):
            depth, i = depth - 1, i + 2
        else:
            i += 1
    return i


def token_end(text: str, i: int) -> int | None:
    """Where the token that starts at i ends; None when it is a string that does not."""
    c = text[i]
    if m := RAW_STRING_START.match(text, i):
        closer = '"' + m.group(1)
        end = text.find(closer, m.end())
        return None if end < 0 else end + len(closer)
    if c == '"' or (c in "bc" and text.startswith('"', i + 1)):
        m = STRING.match(text, i)
        return None if m is None else m.end()
    if m := CHAR.match(text, i) or LIFETIME.match(text, i) or WORD.match(text, i):
        return m.end()
    return i + len(next((o for o in OPERATORS if text.startswith(o, i)), c))


def rust_tokens(text: str) -> list[str] | None:
    """The tokens of a Rust file; None when a string, char or comment does not end."""
    tokens: list[str] = []
    i = 0
    while i < len(text):
        if text[i].isspace():
            i += 1
            continue
        comment = text.startswith(("//", "/*"), i)
        end = comment_end(text, i) if comment else token_end(text, i)
        if end is None:
            return None
        if not comment:
            tokens.append(text[i:end])
        i = end
    return tokens


def outside_brackets(tokens: list[str], i: int) -> Iterator[tuple[int, str | None]]:
    """From i, each token outside brackets and each closer that leads back outside them, with its place. A closer that
    closes nothing, or another kind of bracket, comes as None and ends them."""
    stack: list[str] = []
    for k in range(i, len(tokens)):
        t = tokens[k]
        if t in "([{":
            stack.append(t)
            continue
        if t in PAIRS and (not stack or stack.pop() != PAIRS[t]):
            yield k, None
            return
        if not stack:
            yield k, t


def item_end(tokens: list[str], i: int) -> int | None:
    """Where the item that starts at i ends (after any further outer attributes): after its first `;` outside brackets, or
    after the `}` closing its first block (and a `;` right after it). None when it reaches a `,` (outside `<…>`, which
    holds a signature's generics), a `=>`, its parent's closer or the end first: a field, an argument or an arm, which
    this does not take apart."""
    angles = 0  # `<` minus `>` outside brackets; a `<` that is less-than only keeps a `,` from ending the item
    bounds = False  # past a `where`, whose bounds a `,` separates (no field, argument or arm holds the keyword)
    for k, t in outside_brackets(tokens, i):
        if t == "}":
            return k + 2 if tokens[k + 1 : k + 2] == [";"] else k + 1
        if t == ";":
            return k + 1
        if t is None or t == "=>" or (t == "," and angles <= 0 and not bounds):
            return None
        bounds = bounds or t == "where"
        angles += ANGLES.get(t, 0)
    return None


def balanced(tokens: list[str]) -> bool:
    stack: list[str] = []
    for t in tokens:
        if t in "([{":
            stack.append(t)
        elif t in PAIRS and (not stack or stack.pop() != PAIRS[t]):
            return False
    return not stack


def drop_outer_attributes(out: list[str]) -> None:
    """Remove the outer attributes (`#[…]`, not `#![…]`) that end the tokens kept so far."""
    while out and out[-1] == "]":
        depth, k = 0, len(out) - 1
        while k >= 0:
            depth += {"]": 1, "[": -1}.get(out[k], 0)
            if depth == 0:
                break
            k -= 1
        if k < 1 or out[k - 1] != "#":
            return  # an index or array, or an inner attribute's `!`: not an outer attribute
        del out[k - 1 :]


def outside_tests(text: str) -> list[str] | None:
    """The tokens of a Rust file with every #[cfg(test)] item left out: what the deployed site is built from. None when
    the file cannot be read with confidence (it then counts as changed)."""
    tokens = rust_tokens(text)
    if tokens is None or not balanced(tokens):
        return None
    out: list[str] = []
    i = 0
    while i < len(tokens):
        if tokens[i : i + len(MARK)] == MARK:
            end = item_end(tokens, i + len(MARK))
            if end is None:
                return None
            drop_outer_attributes(out)  # the attributes above the mark are the item's too
            i = end
        else:
            out.append(tokens[i])
            i += 1
    return out


def changed_outside_tests(path: str, base: str, head: str) -> bool:
    """Whether a Rust file differs between base and head outside its #[cfg(test)] items. A file missing on a side, one
    that cannot be read, and any git error count as changed."""
    if not (REVISION.fullmatch(base) and REVISION.fullmatch(head)):
        return True
    try:
        old, new = (outside_tests(git("show", f"{rev}:{path}")) for rev in (base, head))
    except (subprocess.CalledProcessError, UnicodeDecodeError):
        return True
    return old is None or new is None or old != new


def deploys(files: list[str] | None, base: str = "", head: str = "HEAD") -> bool:
    """Whether a push with these changed files deploys; None (the change is not known) deploys. With the base, a served
    Rust file whose only change is inside #[cfg(test)] items does not count: no code the site is built from changed."""
    if files is None:
        return True

    def counts(f: str) -> bool:
        if not served(f):
            return False
        return not (base and f.endswith(".rs")) or changed_outside_tests(f, base, head)

    return any(counts(f) for f in files)


def behind(base: str, head: str) -> bool:
    """Whether base is an ancestor of head (or head itself), so that the diff between them is what head adds."""
    if not (REVISION.fullmatch(base) and REVISION.fullmatch(head)):
        return False
    try:
        git("merge-base", "--is-ancestor", base, head)
        return True
    except subprocess.CalledProcessError:
        return False


def describe(rule: dict | None) -> str:
    if rule is None:
        return "no rule: all"
    return "docs" if rule.get("docs") else str(rule["specs"])


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--event", default="pull_request")
    ap.add_argument("--base", default="")
    ap.add_argument("--head", default="HEAD")
    ap.add_argument("files", nargs="*", help="the files, instead of git diff (for trying)")
    a = ap.parse_args()

    rules = json.loads((ROOT / "scripts" / "ci" / "spec-map.json").read_text(encoding="utf-8"))
    tiers = json.loads((ROOT / "tests" / "e2e" / "tiers.json").read_text(encoding="utf-8"))
    every = sorted(p.name[: -len(".spec.ts")] for p in (ROOT / "tests" / "e2e" / "tests").glob("*.spec.ts"))
    if a.files:
        files = a.files
    elif a.event == "push" and not behind(a.base, a.head):
        files = None  # the last deploy is not behind this push (or not known): everything is new
    else:
        files = changed_files(a.base, a.head)
    if files is None:
        print("The change is not known: everything runs.")
        s = Selection(all=True, tiers=tiers)
    else:
        # A change of a version number alone leaves nothing to test but the unit tests.
        s = select(rules, every, files, tiers, empty_means_none=True)
        for f in files:
            print(f"  {f}: {describe(rule_for(rules, f))}")
    if a.event != "pull_request" and not s.docs_only:
        s = Selection(all=True, version=s.version, tiers=tiers)
    out = {
        "rust": str(s.rust).lower(),
        "wasm": str(s.wasm).lower(),
        "version": str(s.version).lower(),
        "browser": str(s.browser).lower(),
        "ui": str(s.ui).lower(),
        "integration": str(s.integration).lower(),
        "e2e": str(s.e2e).lower(),
        "e2e_specs": s.spec_args("e2e"),
    }
    if a.event == "push":
        out["deploy"] = str(deploys(files, "" if a.files else a.base, a.head)).lower()
    print(json.dumps(out))
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as fh:
            fh.writelines(f"{k}={v}\n" for k, v in out.items())
    return 0


if __name__ == "__main__":
    sys.exit(main())
