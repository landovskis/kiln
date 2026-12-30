"""Tests of accept.py: the shared lists, which may only gain entries, and the modes."""

from __future__ import annotations

import pytest

import accept

ORDINARY = ("100644", "100644")


def problems(path: str, before: str | None, after: str | None, mode: tuple[str, str] = ORDINARY) -> list[str]:
    return accept.scope_problems([path], lambda _: (before, after), lambda *_: False, {path: mode})


def test_a_list_may_gain_an_entry() -> None:
    assert problems("tests/e2e/tiers.json", '{"ui": ["a"]}', '{"ui": ["a", "b"]}') == []


def test_a_list_may_not_lose_one() -> None:
    found = problems("tests/e2e/tiers.json", '{"ui": ["a"]}', '{"ui": []}')
    assert found == ["tests/e2e/tiers.json: an entry removed, changed, reordered or repeated, and it may only gain entries"]


@pytest.mark.parametrize(
    ("mode", "why"),
    [
        (("000000", "120000"), "a symbolic link or a submodule"),
        (("000000", "100755"), "a new executable, or a file of another unusual mode (100755)"),
        (("100644", "100755"), "its mode changed, from 100644 to 100755"),
    ],
)
def test_a_change_of_mode_is_refused(mode: tuple[str, str], why: str) -> None:
    assert problems("web/a.js", None, "x", mode) == [f"web/a.js: {why}"]


def test_protected_is_matched_without_regard_to_case() -> None:
    assert problems("crates/x/src/Claude.md", None, "x") == ["crates/x/src/Claude.md: protected: the rules the code is written by"]
