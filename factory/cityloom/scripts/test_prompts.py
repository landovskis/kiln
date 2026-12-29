"""The station prompts and the app capture work CityLoom with Bazel: no Cargo, nothing that was removed, and no `just`
recipe that CityLoom does not have."""

from __future__ import annotations

import os
import re
from pathlib import Path

import pytest

import faults
import gate

FACTORY = Path(__file__).resolve().parent.parent
AGENTS = sorted((FACTORY / "agents").glob("*.md"))
CAPTURE = FACTORY / "scripts" / "capture-app.sh"

# Cargo, the old factory folder and server crate, and a command no station can finish: the
# implementer's sandbox cannot reach GitHub, which a repin needs.
GONE = ("cargo ", "Cargo.", "cargo-mutants", ".claude/factory", "cityloom_server", "repin")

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
    text = (FACTORY / "agents" / name).read_text(encoding="utf-8")
    assert "third_party/crates.MODULE.bazel" in text
    assert re.search(r"third-party crate.{0,160}?\ba person\b", text), "the prompt says who makes a crate change"


@pytest.mark.parametrize("name", ["planner.md", "test-writer.md", "implement.md"])
def test_what_the_import_cannot_change_in_a_build_file_is_a_persons(name: str) -> None:
    text = (FACTORY / "agents" / name).read_text(encoding="utf-8")
    for limit in ("one entry per line", "`replaced = {}`", "`data`"):
        assert limit in text, limit


def prompt(name: str) -> str:
    return (FACTORY / "agents" / name).read_text(encoding="utf-8")


def test_triage_may_choose_the_tests_flow() -> None:
    text = prompt("triage.md")
    assert "**tests** flow is new tests of code that already works" in text
    assert "It is off" not in text and "hands the issue to a person" not in text
    assert "A browser test, or a test of a `view!`'s markup or of CSS, cannot be proved yet: needs-review" in text


def test_the_planner_is_given_the_plan_the_tests_flow_checks() -> None:
    text = prompt("planner.md")
    plan = text[text.index("## The tests plan") :]
    block = plan[plan.index("```\n") + 4 :]
    headings = re.findall(r"^## (.+)$", block[: block.index("\n```")], re.MULTILINE)
    # `plan_check.rs` `required(Flow::Tests)`, in its order.
    assert headings == ["Change", "Where", "Tests", "Faults", "Release", "Out of scope"]
    # The kinds and the limit are the gate's.
    assert set(re.findall(r'"(\w+)": \[\{ "file"', plan)) == set(faults.KINDS)
    assert f"At most {gate.LIMITS['native']} entries" in plan


def test_the_test_writer_is_told_the_tests_flow_and_what_its_gate_refuses() -> None:
    text = prompt("test-writer.md")
    flow = text[text.index("## The tests flow") :]
    # How Kiln heads what that station is given (`sandbox::runner::test_writer_job`).
    assert "`Plan (without its faults)`" in flow
    for refused in ("`json!`", "`date!`", "`include_str!`", "`env!`", "no helper", "reads no file", "no browser spec"):
        assert refused in flow, refused
    assert '"bugs"' in flow, "the answer's shape"
    assert f"{gate.REPEATS} times" in flow.replace("ten times", "10 times")


@pytest.mark.parametrize("name", ["reviewer.md", "evidence-check.md"])
def test_who_judges_a_change_knows_the_tests_flow(name: str) -> None:
    text = prompt(name)
    assert "(`code`, `docs` or `tests`)" in text
    assert "For the **tests** flow" in text


def test_the_evidence_check_judges_the_tests_flow_by_the_gates_report_alone() -> None:
    # Kiln runs no test of the branch for the evidence: it would run on the host, or prove nothing the gate has not.
    text = prompt("evidence-check.md")
    flow = next(line for line in text.splitlines() if line.startswith("For the **tests** flow"))
    assert "own output" not in flow and "from the runs" not in flow
    assert "`caught:` line" in flow and "`[cut]`" in flow
    assert "the faults were run at" in flow, "a proof kept over a rebase is no gap"


def test_the_reviewer_never_names_a_fault() -> None:
    assert "who must never learn the faults" in prompt("reviewer.md")


def test_the_merge_station_is_told_of_the_mode_kiln_gives_it() -> None:
    text = (FACTORY / "agents" / "merge.md").read_text(encoding="utf-8")
    assert "`Mode: kiln`" in text
    assert "treadle" not in text.lower()


def test_the_merge_station_commits_nothing_where_its_final_tests_cannot_run() -> None:
    text = (FACTORY / "agents" / "merge.md").read_text(encoding="utf-8")
    kiln = text[text.index("## Kiln mode") : text.index("## What you are given")]
    rule = "cannot run (as opposed to a test that fails), reply `stop` and commit nothing"
    assert rule in kiln
    assert kiln.index(rule) < kiln.index("commit each fix on its own"), "it is checked before the first commit"


def test_the_app_is_built_with_cityloom_recipes_and_its_server_started() -> None:
    text = CAPTURE.read_text(encoding="utf-8")
    for needed in ("\njust build ", "\njust server ", "target/e2e/cityloom_api "):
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
