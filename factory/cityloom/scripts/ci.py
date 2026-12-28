"""CityLoom's CI rules, as its main checkout has them.

The gates live outside every checkout, so they are told where the served one's main checkout is (`gate.py --main`) and
load `scripts/ci/ci_changes.py` from there: never from the branch they judge. `bind` does that once, and `glob`,
`rule_for` and `root` are then the checkout's. Standard library only.
"""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path
from types import ModuleType

_bound: ModuleType | None = None


def bind(main: Path) -> None:
    """Loads `<main>/scripts/ci/ci_changes.py`. Raises whatever stops that: a missing file, or one that does not run."""
    global _bound
    path = Path(main).resolve() / "scripts" / "ci" / "ci_changes.py"
    spec = importlib.util.spec_from_file_location("ci_changes", path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module  # where its dataclasses look themselves up
    spec.loader.exec_module(module)
    _bound = module


def _checkouts() -> ModuleType:
    if _bound is None:
        raise RuntimeError("ci.bind has not been called: no main checkout to read CI's rules from")
    return _bound


def root() -> Path:
    """The main checkout."""
    return _checkouts().ROOT


def glob(pattern: str, path: str) -> bool:
    return _checkouts().glob(pattern, path)


def rule_for(spec: dict, path: str) -> dict | None:
    return _checkouts().rule_for(spec, path)
