"""The product owner's two checks: what it may accept in the user's place (`gate.py accept-scope`), and whether its
verdict carries its proof (`gate.py verdict`).

An accepted pull request merges with no action from the user, and merging deploys, so this fails closed: what cannot be
read or parsed is refused. A change waits for the user when it touches a path outside those a feature is made of, a path
with a name that starts with a dot, or a type of file its folder does not admit (`ALLOWED`), or what the product owner
is judged by (`PROTECTED`), or is of a risky kind (`RISKY`), or changes more than the version in `version.bzl`
(`VERSION_FILES`). The shared lists a feature must add itself to (`LISTS`) may only gain entries. So does a change that is not to an
ordinary file's content: a link, a submodule or a mode.

A verdict passes only in the shape the product owner returns, naming the judged head, and with the screenshot and the
script of each criterion it reports as files in the judgment's own scratch folder: a screenshot a PNG, a script neither
one of the screenshots nor the verdict file. That says nothing of whether the judgment is sound. It fails closed too:
what the shape does not have is refused.

Standard library only; test_accept.py and test_gate.py test it. `ci.bind` comes before accept-scope (ci.py).
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Callable, List, Mapping, NamedTuple, Optional, Tuple

from ci import glob

_EDITOR = "crates/cityloom_editor"

# Where a feature's own files are, each folder with the types of file it admits: those of source, messages, markup,
# styles, images, fonts, test data and documentation git tracks there, and no type that only configures a tool. A path
# no folder names, a dotfile or anything in a folder whose name starts with a dot, a file without an extension and any
# other extension are refused; the case counts. Besides these, only `LISTS` and `VERSION_FILES` may change, each by its
# own rule.
ALLOWED = (
    ("crates/*/src/**", ("rs", "ftl", "md")),
    ("crates/*/tests/**", ("rs", "json", "osm")),
    ("web/**", ("html", "css", "js", "svg", "png", "ttf", "pbf", "txt")),
    ("tests/e2e/tests/**", ("ts",)),
    ("tests/e2e/fixtures/**", ("osm", "pbf")),
    ("website/docs/**", ("md",)),
    ("website/i18n/**", ("md", "json")),
    ("website/sidebars.ts", ("ts",)),
    ("docs/**", ("md",)),
)

_AGENTS = "instructions or configuration of an agent"
_TOOLS = "configuration of a tool that builds, checks or reads the change"

# The rules, the standard and what decides whether a check passes. A name that starts `**/` is refused at any depth, an
# allowed folder's included. These and `RISKY` are matched without regard to case (`_names`).
PROTECTED = (
    ("**/.claude/**", "the factory itself"),
    (".kiln/**", "what Kiln runs on its host"),
    (".github/**", "the repository's automation and CI"),
    ("scripts/**", "the scripts that check and ship the product"),
    ("crates/*/src/**/*_guard.rs", "a guard"),
    (f"{_EDITOR}/src/guard_sources.rs", "a guard"),
    ("crates/cityloom_shared/src/shared/contrast.rs", "a guard"),
    ("**/BUILD.bazel", "what Bazel builds and tests"),
    ("**/*.bzl", "the rules Bazel builds and tests by"),
    ("PRODUCT.md", "the standard a feature is judged by"),
    ("**/CLAUDE.md", "the rules the code is written by"),
    ("DESIGN.md", "the rules of the design"),
    ("docs/glossary-fr-ca.md", "the terms of the French wording"),
    ("justfile", "what the checks run"),
    ("sonar-project.properties", "what the analysis checks"),
    ("tests/e2e/playwright.config.ts", "what the browser tests run"),
    ("**/CLAUDE.local.md", _AGENTS),
    ("**/AGENTS.md", _AGENTS),
    ("**/.mcp.json", _AGENTS),
    ("**/.npmrc", _TOOLS),
    ("**/npm-shrinkwrap.json", _TOOLS),
    ("**/tsconfig*.json", _TOOLS),
    ("**/.cargo/**", _TOOLS),
    ("**/.prettierrc*", _TOOLS),
    ("**/.prettierignore", _TOOLS),
    ("**/.gitattributes", _TOOLS),
    ("**/.gitmodules", _TOOLS),
    ("**/prettier.config.*", _TOOLS),
    ("**/jsconfig*.json", _TOOLS),
    ("**/.ignore", _TOOLS),
    ("**/.editorconfig", _TOOLS),
    ("**/clippy.toml", _TOOLS),
    ("**/.clippy.toml", _TOOLS),
)

_ACCOUNTS = "accounts, sign-in, sharing or sync"
_STORED = "stored data or its migration"
_DEPENDENCIES = "dependencies or the format they are checked against"
_DEPLOYMENT = "deployment"

# The first entry that names a path gives its reason.
RISKY = (
    ("crates/cityloom_store/**", _STORED),
    ("**/store.rs", _STORED),
    ("**/store/**", _STORED),
    ("crates/cityloom_project/src/project/migrate.rs", _STORED),
    ("crates/cityloom_project/src/project/migrate/**", _STORED),
    ("crates/cityloom_api/**", f"the server ({_ACCOUNTS})"),
    ("crates/cityloom_worker/**", f"the worker ({_ACCOUNTS})"),
    ("crates/cityloom_account/**", _ACCOUNTS),
    ("crates/cityloom_share/**", _ACCOUNTS),
    ("crates/cityloom_sync/**", _ACCOUNTS),
    # Tests that need more than one slice: what holds the sync, the accounts, sharing and the stored data to their
    # behaviour.
    (f"{_EDITOR}/src/across/city_store.rs", _STORED),
    (f"{_EDITOR}/src/across/project_store.rs", _STORED),
    (f"{_EDITOR}/src/across/project_migration.rs", _STORED),
    (f"{_EDITOR}/src/across/project_freed_streets.rs", _STORED),
    (f"{_EDITOR}/src/across/sync_vm.rs", _ACCOUNTS),
    (f"{_EDITOR}/src/across/sync_local.rs", _ACCOUNTS),
    (f"{_EDITOR}/src/across/account_vm.rs", _ACCOUNTS),
    (f"{_EDITOR}/src/across/shell_session.rs", _ACCOUNTS),
    (f"{_EDITOR}/src/across/shell_page.rs", _ACCOUNTS),
    (f"{_EDITOR}/src/across/project_home.rs", _ACCOUNTS),
    ("web/account.*", _ACCOUNTS),
    ("web/share.*", _ACCOUNTS),
    # The offline copies the worker answers from, and the script that reads the browser's storage when a page fails.
    ("web/sw.js", _STORED),
    ("web/boot.js", _STORED),
    # What keeps a person's work, signs them in, shares it or carries it to the sync: the browser's storage and the
    # ports to it, the header's sign-in and share menus, a project's context and copies, and each slice's records.
    ("crates/cityloom_shared/src/shared/platform.rs", _STORED),
    ("crates/cityloom_shared/src/shared/scoped.rs", _STORED),
    ("crates/cityloom_shared/src/shared/offline.rs", _STORED),
    ("crates/cityloom_shared/src/shared/keeper.rs", _STORED),
    ("crates/cityloom_shared/src/shared/ports.rs", _STORED),
    ("crates/cityloom_shell/src/shell/session.rs", _ACCOUNTS),
    ("crates/cityloom_shell/src/shell/session_view.rs", _ACCOUNTS),
    ("crates/cityloom_shell/src/shell/share_view.rs", _ACCOUNTS),
    ("crates/cityloom_project/src/project/copies.rs", _ACCOUNTS),
    ("crates/cityloom_project/src/project/context.rs", _ACCOUNTS),
    ("crates/cityloom_presentation/src/presentation/offline.rs", _STORED),
    ("crates/*/src/*/records.rs", _ACCOUNTS),
    # The street model builder and the crates it is built from: their code runs in the deploy job.
    ("crates/streets/cityloom_streetmodel_builder/**", _DEPLOYMENT),
    ("crates/streets/cityloom_streetsmodel/**", _DEPLOYMENT),
    ("crates/transit/cityloom_transitmodel/**", _DEPLOYMENT),
    ("**/node_modules/**", _DEPENDENCIES),
    ("web/vendor/**", _DEPENDENCIES),
    ("web/pkg/**", "what the build makes"),
    ("**/package.json", _DEPENDENCIES),
    ("**/package-lock.json", _DEPENDENCIES),
    ("**/package.yaml", _DEPENDENCIES),
    ("**/rustfmt.toml", _DEPENDENCIES),
    ("**/.rustfmt.toml", _DEPENDENCIES),
    ("deploy/**", _DEPLOYMENT),
    ("dockerfiles/**", _DEPLOYMENT),
    ("**/railway*", _DEPLOYMENT),
    ("**/.railway*", _DEPLOYMENT),
)

# The file a feature changes to raise the product's version, in that line alone.
VERSION_FILES = ("version.bzl",)

# A feature adds itself to these, which are in protected folders or decide which tests run.
_SPEC_MAP = "scripts/ci/spec-map.json"
LISTS = ("scripts/ci/features.json", _SPEC_MAP, "tests/e2e/tiers.json")

# git's modes of a tree entry: none (the path is not there), an ordinary file, a symbolic link and a submodule.
_ABSENT, _FILE, _LINK, _SUBMODULE = "000000", "100644", "120000", "160000"

Reader = Callable[[str], Tuple[Optional[str], Optional[str]]]
VersionOnly = Callable[[str, str, str], bool]


def _names(pattern: str, path: str) -> bool:
    """Whether a refusing pattern names the path. Without regard to case: on a file system that ignores it (macOS's),
    `Claude.md` is read as `CLAUDE.md`. What lets a path through (`ALLOWED`, `LISTS`, `VERSION_FILES`) is exact."""
    return glob(pattern.casefold(), path.casefold())


def _reason_in(table: Tuple[Tuple[str, str], ...], path: str) -> Optional[str]:
    return next((reason for pattern, reason in table if _names(pattern, path)), None)


def _unique_keys(pairs: List[Tuple[str, object]]) -> dict:
    found = dict(pairs)
    if len(found) != len(pairs):
        raise ValueError("a key is there twice")
    return found


def _not_json(constant: str) -> object:
    raise ValueError(f"{constant} is not JSON")


def _parse(text: str) -> object:
    return json.loads(text, object_pairs_hook=_unique_keys, parse_constant=_not_json)


def _same(before: object, after: object) -> bool:
    """Equal as JSON: unlike `==`, true is not 1."""
    return json.dumps(before, sort_keys=True) == json.dumps(after, sort_keys=True)


def _id_of(item: object) -> Optional[str]:
    found = item.get("id") if isinstance(item, dict) else None
    return found if isinstance(found, str) else None


def _only_gains(before: object, after: object) -> bool:
    """Whether `after` is `before` with entries added: every key and item of `before` is there, the items in their order,
    and nothing else differs. Items with an `id` are matched by it and may gain entries; others must be equal."""
    if isinstance(before, dict):
        return isinstance(after, dict) and all(k in after and _only_gains(v, after[k]) for k, v in before.items())
    if not isinstance(before, list):
        return _same(before, after)
    if not isinstance(after, list):
        return False
    # An id used twice would let the entry that counts be one that was never compared.
    ids = [i for i in map(_id_of, after) if i is not None]
    if len(ids) != len(set(ids)):
        return False
    left = iter(after)
    for old in before:
        wanted = _id_of(old)
        if wanted is None:
            if not any(_same(old, new) for new in left):
                return False
        else:
            match = next((new for new in left if _id_of(new) == wanted), None)
            if match is None or not _only_gains(old, match):
                return False
    return True


def _list_problem(path: str, before: Optional[str], after: Optional[str]) -> Optional[str]:
    if before is None or after is None:
        return "a shared list added or deleted, and one may only gain entries"
    try:
        old, new = _parse(before), _parse(after)
        if path == _SPEC_MAP:
            # The rules are first-match, so an added one can stop specs running: only the groups may gain.
            if not (isinstance(old, dict) and isinstance(new, dict)):
                return "not the object the spec map is"
            rest_old = {k: v for k, v in old.items() if k != "groups"}
            rest_new = {k: v for k, v in new.items() if k != "groups"}
            if not _same(rest_old, rest_new):
                return "changed outside its groups (its rules are first-match, so even an added one can stop specs running)"
        if not _only_gains(old, new):
            return "an entry removed, changed, reordered or repeated, and it may only gain entries"
    except (ValueError, RecursionError) as why:
        return f"cannot be compared as JSON ({why})"
    return None


def _mode_problem(before: str, after: str) -> Optional[str]:
    """Why a change from one mode to another is refused. A link or a submodule brings in what no path here names, and
    what a file may do is not a feature."""
    if {before, after} & {_LINK, _SUBMODULE}:
        return "a symbolic link or a submodule"
    if before == _ABSENT:
        return None if after == _FILE else f"a new executable, or a file of another unusual mode ({after})"
    if after not in (before, _ABSENT):
        return f"its mode changed, from {before} to {after}"
    return None


def _place_problem(path: str) -> Optional[str]:
    """Why a path no rule names is not one of a feature's files: a name in it, where it is, or what type it is."""
    if any(segment.startswith(".") for segment in path.split("/")):
        return "a file or folder whose name starts with a dot"
    types = next((types for folder, types in ALLOWED if glob(folder, path)), None)
    if types is None:
        return "outside the folders a feature is made of"
    name = path.rsplit("/", 1)[-1]
    _, dot, extension = name.rpartition(".")
    if not dot or extension not in types:
        return "not a type of file a feature has in that folder"
    return None


def _problem(path: str, mode: Tuple[str, str], read: Reader, version_only: VersionOnly) -> Optional[str]:
    if not path.isprintable():
        return "a path with a control or unprintable character, which no pattern can be trusted to match"
    why = _mode_problem(*mode)
    if why:  # before the content, which for a link is only where it points
        return why
    if path in LISTS:  # before PROTECTED, which names the folder of two of them
        return _list_problem(path, *read(path))
    if path in VERSION_FILES:  # before PROTECTED, which names every .bzl file
        before, after = read(path)
        if before is not None and after is not None and version_only(path, before, after):
            return None
        return "protected: only the version may change in this file"
    reason = _reason_in(PROTECTED, path)
    if reason:
        return f"protected: {reason}"
    reason = _reason_in(RISKY, path)
    if reason:
        return f"risky: {reason}"
    return _place_problem(path)


def scope_problems(
    changed: List[str], read: Reader, version_only: VersionOnly, modes: Mapping[str, Tuple[str, str]]
) -> List[str]:
    """Why the product owner may not accept a change to the files `changed`, one problem per refused path. `read(path)`
    is the file's text at the base and at the head, None where it is absent; `modes[path]` is git's mode of it at each."""
    problems = []
    for path in sorted(changed):
        why = _problem(path, modes[path], read, version_only)
        if why:
            shown = path if path.isprintable() else repr(path)
            problems.append(f"{shown}: {why}")
    return problems


# The product owner's verdict: what it says, the four criteria it judges by, and the keys of its three objects. A key
# that is not here is refused, so nothing it says (a finding under a misspelt key) is passed over.
VERDICTS = ("accept", "reject", "cannot-judge")
CRITERIA = (1, 2, 3, 4)
_VERDICT_KEYS = ("verdict", "head", "reason", "criteria", "findings", "ideas")
_CRITERION_KEYS = ("id", "did", "saw", "screenshot", "script")
_FINDING_KEYS = ("criterion", "observed", "steps")
_PROOF_KEYS = ("screenshot", "script")
_PNG = b"\x89PNG\r\n\x1a\n"  # how every PNG file starts


def _blank(value: object) -> bool:
    return not isinstance(value, str) or not value.strip()


def _unknown_keys(where: str, found: dict, known: Tuple[str, ...]) -> List[str]:
    return [f"{where}: unknown key {key!r}" for key in found if key not in known]


def _blank_keys(where: str, found: dict, keys: Tuple[str, ...]) -> List[str]:
    return [f"{where}: `{key}` is missing, blank or not text" for key in keys if _blank(found.get(key))]


def _criterion(value: object) -> Optional[int]:
    """`value` when it is a criterion's number: an integer, which in JSON neither true nor 1.0 is."""
    return value if type(value) is int and value in CRITERIA else None


def _objects(verdict: dict, key: str, required: bool) -> Tuple[List[Tuple[str, dict]], List[str]]:
    """The objects of the list `verdict[key]`, each with the name a problem calls it by, and why the rest is refused."""
    if key not in verdict and not required:
        return [], []
    items = verdict.get(key)
    if not isinstance(items, list):
        return [], [f"`{key}` is not a list"]
    named = [(f"{key}[{at}]", item) for at, item in enumerate(items)]
    problems = [f"{where} is not an object" for where, item in named if not isinstance(item, dict)]
    return [(where, item) for where, item in named if isinstance(item, dict)], problems


class _ProofFile(NamedTuple):
    """A file a criterion's entry (`where`) names under `key`, found with content in the folder."""

    where: str
    key: str
    name: str
    file: Path


def _proof_file(key: str, name: str, folder: Path) -> Tuple[Optional[Path], Optional[str]]:
    """The file `name` of `folder`, or why it is no proof. Where it is counts once every link is followed, so neither
    `..` nor a link brings in a file from elsewhere, such as an evidence capture."""
    try:
        if Path(name).is_absolute():
            return None, "is an absolute path"
        inside = folder.resolve()
        found = (inside / name).resolve()
        if inside not in found.parents and found != inside:
            return None, "is outside the folder"
        if not found.is_file() or found.stat().st_size == 0:
            return None, "is not a file with content"
        if key == "screenshot":
            with found.open("rb") as file:
                if file.read(len(_PNG)) != _PNG:
                    return None, "is not a PNG"
    except (OSError, ValueError, RuntimeError) as why:  # a name too long or with a NUL, a link to itself
        return None, f"cannot be read ({type(why).__name__})"
    return found, None


def _entry_problems(where: str, entry: dict, folder: Path) -> Tuple[List[str], List[_ProofFile]]:
    """Why a criterion's entry is refused, and the files it names that are there."""
    problems = _unknown_keys(where, entry, _CRITERION_KEYS)
    if _criterion(entry.get("id")) is None:
        problems.append(f"{where}: `id` is not one of the criteria {CRITERIA}")
    problems += _blank_keys(where, entry, ("did", "saw") + _PROOF_KEYS)
    proofs = []
    for key in _PROOF_KEYS:
        name = entry.get(key)
        if _blank(name):
            continue
        file, why = _proof_file(key, name, folder)
        if file is None:
            problems.append(f"{where}: `{key}` {why}: {name!r}")
        else:
            proofs.append(_ProofFile(where, key, name, file))
    return problems, proofs


def _script_problem(script: Path, screenshots: List[Path], verdict_file: Path) -> Optional[str]:
    """Why a script is not one: it is, by whatever name or link, a screenshot or the verdict itself."""
    try:
        if any(script.samefile(screenshot) for screenshot in screenshots):
            return "is also a screenshot"
        if script.samefile(verdict_file):
            return "is the verdict file itself"
    except OSError as why:
        return f"cannot be compared with the other files ({type(why).__name__})"
    return None


def verdict_problems(verdict: object, head: str, folder: Path, verdict_file: Path) -> List[str]:
    """Why the product owner's verdict of `head` does not carry its proof, from the scratch folder `folder`. `verdict`
    is whatever its JSON held, read from `verdict_file`: a wrong type is a problem, never an error."""
    if not isinstance(verdict, dict):
        return ["the verdict is not an object"]
    problems = _unknown_keys("the verdict", verdict, _VERDICT_KEYS)
    kind = verdict.get("verdict")
    if kind not in VERDICTS:
        problems.append(f"`verdict` is {kind!r}, not one of {', '.join(VERDICTS)}")
    if verdict.get("head") != head:
        problems.append(f"`head` is {verdict.get('head')!r}, not the full sha of the worktree's HEAD, {head}")
    if kind == "cannot-judge":
        if _blank(verdict.get("reason")):
            problems.append("a cannot-judge needs its `reason`")
    elif "reason" in verdict:
        problems.append("only a cannot-judge gives a `reason`")
    ideas = verdict.get("ideas", [])
    if not (isinstance(ideas, list) and all(isinstance(idea, str) for idea in ideas)):
        problems.append("`ideas` is not a list of text")

    # A verdict that judged states both lists; one that could not may leave them out, but what it shows needs its proof.
    judged = kind in ("accept", "reject")
    entries, wrong_entries = _objects(verdict, "criteria", judged)
    findings, wrong_findings = _objects(verdict, "findings", judged)
    problems += wrong_entries + wrong_findings
    proofs: List[_ProofFile] = []
    for where, entry in entries:
        wrong, found = _entry_problems(where, entry, folder)
        problems += wrong
        proofs += found
    # Once all are known: one criterion's script may not be another's screenshot either.
    screenshots = [proof.file for proof in proofs if proof.key == "screenshot"]
    for proof in proofs:
        why = _script_problem(proof.file, screenshots, verdict_file) if proof.key == "script" else None
        if why:
            problems.append(f"{proof.where}: `{proof.key}` {why}: {proof.name!r}")
    ids = [_criterion(entry.get("id")) for _, entry in entries]
    problems += [f"criterion {n} has more than one entry" for n in CRITERIA if ids.count(n) > 1]
    for where, finding in findings:
        problems += _unknown_keys(where, finding, _FINDING_KEYS)
        problems += _blank_keys(where, finding, ("observed", "steps"))
        number = _criterion(finding.get("criterion"))
        if number is None or number not in ids:
            problems.append(f"{where}: `criterion` names no criterion that has an entry")
    if kind == "accept":
        problems += [f"an accept needs an entry for criterion {n}" for n in CRITERIA if n not in ids]
        if verdict.get("findings"):
            problems.append("an accept may have no finding")
    if kind == "reject" and verdict.get("findings") == []:
        problems.append("a reject needs a finding")
    return problems


def read_verdict(path: Path) -> object:
    """The verdict file's JSON, read as strictly as the shared lists are; OSError, ValueError or RecursionError when it
    cannot be."""
    return _parse(path.read_text(encoding="utf-8"))
