"""What every test of the gates shares."""

from __future__ import annotations

from pathlib import Path

import pytest

import ci

# A stand-in for CityLoom's main checkout: its `scripts/ci`, copied.
CHECKOUT = Path(__file__).resolve().parent / "testdata" / "checkout"


@pytest.fixture(autouse=True)
def bound_to_the_checkout() -> None:
    ci.bind(CHECKOUT)
