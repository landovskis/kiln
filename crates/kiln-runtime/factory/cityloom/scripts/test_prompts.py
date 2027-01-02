"""The station prompts and the app capture work CityLoom with Bazel: no Cargo, nothing that was removed, and no `just`
recipe that CityLoom does not have."""

from __future__ import annotations

import os
import re
from pathlib import Path

import pytest

FACTORY = Path(__file__).resolve().parent.parent
# Shared by every product, beside CityLoom's own factory folder.
PROMPTS = FACTORY.parent / "agents"
AGENTS = sorted(PROMPTS.glob("*.md"))
CAPTURE = FACTORY / "scripts" / "capture-app.sh"

# Cargo, the old factory folder and server crate, the tests flow's section, and a command no station can finish: the
# implementer's sandbox cannot reach GitHub, which a repin needs.
GONE = ("cargo ", "Cargo.", "cargo-mutants", ".claude/factory", "## Faults", "cityloom_server", "repin")

# A recipe as a prompt or a script names it: at the start of a code span or line, or after the variables set for it.
RECIPE = re.compile(r"(?:`|^|[A-Z0-9_]+=\S+ )\s*just ([a-z][a-z0-9-]*)", re.MULTILINE)


def test_there_are_prompts() -> None:
    assert len(AGENTS) >= 10


@pytest.mark.parametrize("path", AGENTS, ids=lambda p: p.name)
def test_a_prompt_names_nothing_that_is_gone(path: Path) -> None:
    text = path.read_text(encoding="utf-8")
    assert [word for word in GONE if word in text] == []


@pytest.mark.parametrize("name", ["planner.md", "test-writer.md", "implement.md", "resolve.md", "merge.md"])
def test_a_crate_change_is_a_persons(name: str) -> None:
    text = (PROMPTS / name).read_text(encoding="utf-8")
    assert "third_party/crates.MODULE.bazel" in text
    assert re.search(r"third-party crate.{0,160}?\ba person\b", text), "the prompt says who makes a crate change"


@pytest.mark.parametrize("name", ["planner.md", "test-writer.md", "implement.md"])
def test_what_the_import_cannot_change_in_a_build_file_is_a_persons(name: str) -> None:
    text = (PROMPTS / name).read_text(encoding="utf-8")
    for limit in ("one entry per line", "`replaced = {}`", "`data`"):
        assert limit in text, limit


def test_the_merge_station_is_told_of_the_mode_kiln_gives_it() -> None:
    text = (PROMPTS / "merge.md").read_text(encoding="utf-8")
    assert "`Mode: kiln`" in text
    assert "treadle" not in text.lower()


def test_the_merge_station_commits_nothing_where_its_final_tests_cannot_run() -> None:
    text = (PROMPTS / "merge.md").read_text(encoding="utf-8")
    kiln = text[text.index("## Kiln mode") : text.index("## What you are given")]
    rule = "cannot run (as opposed to a test that fails), reply `stop` and commit nothing"
    assert rule in kiln
    assert kiln.index(rule) < kiln.index("commit each fix on its own"), "it is checked before the first commit"


def test_the_app_is_built_with_cityloom_recipes_and_its_server_started() -> None:
    text = CAPTURE.read_text(encoding="utf-8")
    for needed in (
        "./scripts/build.sh --quick",
        "//crates/server/cityloom_api:cityloom_api",
        "bazel-bin/crates/server/cityloom_api/cityloom_api ",
        "//tests/e2e:playwright -- screenshot",
    ):
        assert needed in text, needed
    for gone in ("cargo", "CARGO", "cityloom_server"):
        assert gone not in text, gone


def test_every_recipe_named_is_one_of_cityloom() -> None:
    root = os.environ.get("CITYLOOM_ROOT")
    if not root:
        pytest.skip("set CITYLOOM_ROOT to a cityloom checkout to run this test")
    justfile = (Path(root) / "justfile").read_text(encoding="utf-8")
    recipes = set(re.findall(r"^([a-z][a-z0-9-]*)(?:[ \t][^\n]*?)?:(?!=)", justfile, re.MULTILINE))
    unknown = {(path.name, name) for path in [*AGENTS, CAPTURE] for name in RECIPE.findall(path.read_text(encoding="utf-8"))}
    assert sorted((file, name) for file, name in unknown if name not in recipes) == []


def test_a_breakdowns_tasks_are_independent_of_each_other() -> None:
    """Kiln files the tasks at once and builds them in any order: an order the list states would be lost."""
    breakdown = (PROMPTS / "breakdown.md").read_text(encoding="utf-8")
    review = (PROMPTS / "feature-review.md").read_text(encoding="utf-8")
    assert "a chain of dependent changes is one task" in breakdown
    assert "any order" in breakdown and "any order" in review
    for allowed in ("the task it must follow", "in the order to build them", "the order is the list's"):
        assert allowed not in breakdown + review, allowed
