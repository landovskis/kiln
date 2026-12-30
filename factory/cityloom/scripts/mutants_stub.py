#!/usr/bin/env python3
"""A stub workspace through which `cargo mutants --list` lists a served repository's faults without building it.

The repository's crates are built by Bazel, and listing needs only their source text. The stub is a Cargo workspace of
manifests with no dependencies, one per crate folder (a directory under `crates/` that holds `src/lib.rs` or
`src/main.rs`, nested ones included), each with a `src` symlink into the repository. It is written in a scratch folder,
never in the repository. Standard library only.
"""

from __future__ import annotations

import os
from pathlib import Path
from typing import List

_SKIPPED = {"target", "node_modules", ".git"}


def crate_folders(repo: Path) -> List[Path]:
    """The crate folders of `repo`, relative to it and sorted."""
    base = repo / "crates"
    found: List[Path] = []
    for here, dirs, _ in os.walk(base):
        dirs[:] = sorted(d for d in dirs if d not in _SKIPPED and d != "src")
        folder = Path(here)
        if (folder / "src/lib.rs").is_file() or (folder / "src/main.rs").is_file():
            found.append(folder.relative_to(repo))
        # the walk skips `src` itself (a crate's own modules are no crates) but still reaches nested crate folders
    return sorted(found)


def write(repo: Path, scratch: Path) -> Path:
    """Write the stub workspace into `scratch` and return its root. Raises ValueError if `scratch` is inside `repo`, or if
    two crate folders share a name (a Cargo workspace cannot hold two packages of one name)."""
    repo, scratch = repo.resolve(), scratch.resolve()
    if scratch == repo or repo in scratch.parents:
        raise ValueError(f"the stub is written outside the repository, not in {scratch}")
    folders = crate_folders(repo)
    names: dict[str, Path] = {}
    for folder in folders:
        if folder.name in names:
            raise ValueError(f"two crate folders are named {folder.name}: {names[folder.name]} and {folder}")
        names[folder.name] = folder
    root = scratch / "mutants-stub"
    root.mkdir(parents=True, exist_ok=True)
    members = ", ".join(f'"{folder.as_posix()}"' for folder in folders)
    (root / "Cargo.toml").write_text(f'[workspace]\nresolver = "2"\nmembers = [{members}]\n')
    for folder in folders:
        target = root / folder
        target.mkdir(parents=True, exist_ok=True)
        manifest = f'[package]\nname = "{folder.name}"\nversion = "0.0.0"\nedition = "2024"\n'
        if (repo / folder / "src/lib.rs").is_file():
            manifest += '\n[lib]\npath = "src/lib.rs"\n'
        if (repo / folder / "src/main.rs").is_file():
            manifest += f'\n[[bin]]\nname = "{folder.name}"\npath = "src/main.rs"\n'
        (target / "Cargo.toml").write_text(manifest)
        link = target / "src"
        if link.is_symlink() or link.exists():
            link.unlink()
        link.symlink_to(repo / folder / "src")
    return root
