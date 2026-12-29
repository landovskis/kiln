"""Tests of faults.py and mutants_stub.py: the faults the tests flow puts into code, and the stub workspace that lists them."""

from __future__ import annotations

import json
import shutil
import subprocess
import tomllib
from pathlib import Path

import pytest

import faults
import mutants_stub


def clone(root: Path) -> Path:
    """A served repository of its own: a library crate, a binary crate and a nested crate, and a folder that is no crate."""
    (root / "crates/alpha/src").mkdir(parents=True)
    (root / "crates/alpha/src/lib.rs").write_text("pub fn one() -> u32 {\n    1\n}\n")
    (root / "crates/bravo/src").mkdir(parents=True)
    (root / "crates/bravo/src/main.rs").write_text("fn main() {}\n")
    (root / "crates/streets/charlie/src").mkdir(parents=True)
    (root / "crates/streets/charlie/src/lib.rs").write_text("pub fn two() -> u32 {\n    2\n}\n")
    (root / "crates/docs").mkdir(parents=True)
    (root / "crates/docs/readme.txt").write_text("not a crate\n")
    return root


def test_the_stub_names_a_package_per_crate_folder(tmp_path: Path) -> None:
    repo = clone(tmp_path / "repo")
    stub = mutants_stub.write(repo, tmp_path / "scratch")
    root = tomllib.loads((stub / "Cargo.toml").read_text())
    assert root["workspace"]["resolver"] == "2"
    assert sorted(root["workspace"]["members"]) == ["crates/alpha", "crates/bravo", "crates/streets/charlie"]
    alpha = tomllib.loads((stub / "crates/alpha/Cargo.toml").read_text())
    assert alpha["package"] == {"name": "alpha", "version": "0.0.0", "edition": "2024"}
    assert alpha["lib"] == {"path": "src/lib.rs"}
    assert "bin" not in alpha
    bravo = tomllib.loads((stub / "crates/bravo/Cargo.toml").read_text())
    assert bravo["bin"] == [{"name": "bravo", "path": "src/main.rs"}]
    assert "lib" not in bravo
    charlie = tomllib.loads((stub / "crates/streets/charlie/Cargo.toml").read_text())
    assert charlie["package"]["name"] == "charlie"
    assert not (stub / "crates/docs").exists()


def test_the_stub_has_no_dependencies_and_symlinks_src(tmp_path: Path) -> None:
    repo = clone(tmp_path / "repo")
    stub = mutants_stub.write(repo, tmp_path / "scratch")
    for manifest in stub.glob("crates/**/Cargo.toml"):
        assert not {"dependencies", "dev-dependencies", "build-dependencies"} & set(tomllib.loads(manifest.read_text()))
    link = stub / "crates/streets/charlie/src"
    assert link.is_symlink()
    assert link.resolve() == (repo / "crates/streets/charlie/src").resolve()


def test_the_stub_is_outside_the_clone(tmp_path: Path) -> None:
    repo = clone(tmp_path / "repo")
    with pytest.raises(ValueError):
        mutants_stub.write(repo, repo / "scratch")
    assert not (repo / "scratch").exists()


def test_a_markup_entry_is_a_spec_error() -> None:
    with pytest.raises(faults.SpecError, match="cannot prove"):
        faults.read_spec(json.dumps({"markup": [{"file": "a.rs", "functions": ["view"]}]}))


def test_a_css_entry_is_a_spec_error() -> None:
    with pytest.raises(faults.SpecError, match="cannot prove"):
        faults.read_spec(json.dumps({"css": [{"file": "a.css", "rule": "a", "property": "color", "to": "red"}]}))


FILES = json.loads((Path(__file__).parent / "testdata" / "fault_files.json").read_text(encoding="utf-8"))  # plan_check.rs reads it too


def spec_of(kind: str, file: object) -> str:
    return json.dumps({kind: [{"file": file, "functions" if kind == "rust" else "messages": ["f"]}]})


@pytest.mark.parametrize("kind, file", FILES["taken"])
def test_a_fault_file_under_crates_is_taken(kind: str, file: str) -> None:
    assert [e.file for e in faults.entries(faults.read_spec(spec_of(kind, file)))] == [file]


@pytest.mark.parametrize("kind, file", FILES["refused"])
def test_a_fault_file_that_is_no_source_of_the_repository_is_a_spec_error(kind: str, file: object) -> None:
    with pytest.raises(faults.SpecError, match="a path under crates/"):
        faults.read_spec(spec_of(kind, file))


def test_a_refused_fault_file_is_shown_bounded_and_plain() -> None:
    with pytest.raises(faults.SpecError) as why:
        faults.read_spec(spec_of("ftl", "../`@someone`\u202e" + "x" * 500))
    assert len(str(why.value)) < 160 and not set("`@\u202e") & set(str(why.value))


def test_no_fault_is_made_of_a_file_outside_the_repository(tmp_path: Path) -> None:
    """Whatever the spec's own check let through: a path that climbs out, an absolute one, a link."""
    repo = clone(tmp_path / "repo")
    secret = tmp_path / "credentials"
    secret.write_text("aws_access_key_id = x\n")
    (repo / "crates/alpha/src/en.ftl").symlink_to(secret)
    (repo / "crates/linked").symlink_to(tmp_path)
    for file in ["../credentials", str(secret), "crates/alpha/src/en.ftl", "crates/linked/credentials"]:
        made, problems = faults.make(repo, {"ftl": [{"file": file, "messages": ["*"]}]}, lambda files: [])
        assert made == [] and len(problems) == 1 and "outside the repository" in problems[0], file
        assert "aws" not in problems[0]
        with pytest.raises(faults.SpecError, match="outside the repository"):
            with faults.applied(repo, faults.Fault("ftl", file, "a", "x", 0, 1, "")):
                pass
        assert secret.read_text() == "aws_access_key_id = x\n"


def test_an_ftl_fault_removes_a_message_a_placeable_or_renames_a_variable() -> None:
    src = "hello = Hi { $name }, you have { $count } items\nbye = Bye\n"
    made = faults.ftl_faults(src, "hello", "a.ftl")
    assert [f.what.split(" ")[0] for f in made] == ["remove", "remove", "remove", "rename", "rename"]
    removed = made[0]
    assert src[: removed.start] + removed.replacement + src[removed.end :] == "bye = Bye\n"
    placeable = made[1]
    assert (src[: placeable.start] + placeable.replacement + src[placeable.end :]).startswith("hello = Hi , you have")
    renamed = made[3]
    assert "$name-mutant" in src[: renamed.start] + renamed.replacement + src[renamed.end :]
    spec = json.dumps({"ftl": [{"file": "crates/a.ftl", "messages": ["hello", "bye"]}]})
    assert [e.name for e in faults.entries(faults.read_spec(spec))] == ["hello", "bye"]


def test_applied_puts_the_file_back_byte_for_byte_on_error(tmp_path: Path) -> None:
    path = tmp_path / "a.ftl"
    original = b"hello = Hi\r\nbye = Bye\r\n"
    path.write_bytes(original)
    fault = faults.ftl_faults(faults.read_text(path), "hello", "a.ftl")[0]
    with pytest.raises(RuntimeError):
        with faults.applied(tmp_path, fault):
            assert path.read_bytes() == b"bye = Bye\r\n"
            raise RuntimeError("boom")
    assert path.read_bytes() == original


def test_rust_faults_skip_test_only_items() -> None:
    src = "pub fn one() -> u32 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    fn helper() -> u32 {\n        2\n    }\n}\n"
    listing = [
        {"file": "a.rs", "function": {"function_name": "one"}, "name": "a.rs:1:5: replace one -> u32 with 0", "replacement": "0",
         "span": {"start": {"line": 2, "column": 5}, "end": {"line": 2, "column": 6}}},
        {"file": "a.rs", "function": {"function_name": "helper"}, "name": "a.rs:8:9: replace helper -> u32 with 0", "replacement": "0",
         "span": {"start": {"line": 8, "column": 9}, "end": {"line": 8, "column": 10}}},
    ]  # fmt: skip
    assert len(faults.rust_faults(listing, src, "a.rs", "one")) == 1
    with pytest.raises(faults.SpecError, match="helper"):
        faults.rust_faults(listing, src, "a.rs", "helper")


@pytest.mark.skipif(shutil.which("cargo-mutants") is None, reason="cargo-mutants is not installed")
def test_the_lister_lists_a_function_through_the_stub(tmp_path: Path) -> None:
    repo = clone(tmp_path / "repo")
    listing = faults.lister(repo, tmp_path / "scratch")(["crates/alpha/src/lib.rs"])
    made = faults.rust_faults(listing, (repo / "crates/alpha/src/lib.rs").read_text(), "crates/alpha/src/lib.rs", "one")
    assert made and all(f.package == "alpha" for f in made)
    assert "0" in {f.replacement for f in made}


def fake_cargo(folder: Path, body: str) -> Path:
    """A `cargo` that runs `body` in place of the real one, first on PATH."""
    folder.mkdir()
    cargo = folder / "cargo"
    cargo.write_text("#!/bin/sh\n" + body + "\n")
    cargo.chmod(0o755)
    return folder


def test_the_lister_gives_cargo_the_environment_it_is_given(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    repo = clone(tmp_path / "repo")
    bin_folder = fake_cargo(tmp_path / "bin", 'echo "[\\"$MARK\\"]"')
    monkeypatch.setenv("PATH", f"{bin_folder}:/usr/bin:/bin")
    assert faults.lister(repo, tmp_path / "scratch", env={"MARK": "seen"})(["crates/alpha/src/lib.rs"]) == ["seen"]


def test_the_lister_gives_up_after_its_timeout(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    repo = clone(tmp_path / "repo")
    bin_folder = fake_cargo(tmp_path / "bin", "sleep 30")
    monkeypatch.setenv("PATH", f"{bin_folder}:/usr/bin:/bin")
    monkeypatch.setattr(faults, "LIST_TIMEOUT", 0.5)
    with pytest.raises(subprocess.TimeoutExpired):
        faults.lister(repo, tmp_path / "scratch")(["crates/alpha/src/lib.rs"])


def test_rust_faults_skip_a_test_only_statement() -> None:
    src = "pub fn one() -> u32 {\n    #[cfg(test)]\n    let _seen = 2;\n    1\n}\n"
    listing = [
        {"file": "a.rs", "function": {"function_name": "one"}, "name": "a.rs:3:17: replace 2 with 0", "replacement": "0",
         "span": {"start": {"line": 3, "column": 17}, "end": {"line": 3, "column": 18}}},
        {"file": "a.rs", "function": {"function_name": "one"}, "name": "a.rs:4:5: replace 1 with 0", "replacement": "0",
         "span": {"start": {"line": 4, "column": 5}, "end": {"line": 4, "column": 6}}},
    ]  # fmt: skip
    assert [f.what for f in faults.rust_faults(listing, src, "a.rs", "one")] == ["replace 1 with 0"]


def test_applied_puts_the_file_back_when_the_write_itself_is_interrupted(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    path = tmp_path / "a.ftl"
    original = b"hello = Hi\nbye = Bye\n"
    path.write_bytes(original)
    fault = faults.ftl_faults(faults.read_text(path), "hello", "a.ftl")[0]
    real = Path.write_bytes
    calls: list[int] = []

    def torn(self: Path, data: bytes) -> int:
        calls.append(1)
        if len(calls) == 1:
            real(self, data[:3])  # truncated, and then the signal lands
            raise KeyboardInterrupt
        return real(self, data)

    monkeypatch.setattr(Path, "write_bytes", torn)
    with pytest.raises(KeyboardInterrupt):
        with faults.applied(tmp_path, fault):
            pass
    assert path.read_bytes() == original


def test_applied_says_when_it_could_not_put_the_file_back(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    path = tmp_path / "a.ftl"
    path.write_bytes(b"hello = Hi\n")
    fault = faults.ftl_faults(faults.read_text(path), "hello", "a.ftl")[0]
    real = Path.write_bytes
    calls: list[int] = []

    def short(self: Path, data: bytes) -> int:
        calls.append(1)
        return real(self, data if len(calls) == 1 else data[:2])

    monkeypatch.setattr(Path, "write_bytes", short)
    with pytest.raises(faults.SpecError, match="could not be put back"):
        with faults.applied(tmp_path, fault):
            pass
