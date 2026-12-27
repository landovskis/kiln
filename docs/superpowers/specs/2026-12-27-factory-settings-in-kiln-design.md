# Kiln carries the factory's settings, prompts and scripts (phase 1)

## Intent

CityLoom removed its software factory (`14399bb4`) and moved to Bazel. Every Kiln loop reads
`.claude/factory/config.json` from the served repository, so every loop is refused. Kiln must supply what it needs
itself.

## Goals

- Intake, deploy and merge run against CityLoom's current `main`.
- Kiln reads nothing under `.claude/factory/` or `.claude/agents/` of the served repository.

## Non-goals

- Porting the gates and their sandbox from Cargo to Bazel: phase 2, designed separately. Implement cannot work before it.
- Plan. The planner prompt and `PLANNER_RED_RULES` describe Cargo (`Cargo.toml`, cargo-mutants), so a plan written now
  would not fit the Bazel gates. Plan stays off until phase 2.
- Keeping merge able to serve a Cargo repository. Kiln serves only CityLoom, so merge moves to Bazel outright.

## Approaches

1. **A settings folder per repository, named in `kiln.toml` (chosen).** The operator sees and edits the files; Kiln
   stays independent of any one product; a change needs no rebuild.
2. Compile the files into the binary. No path to configure, but every prompt edit is a rebuild and Kiln becomes
   CityLoom-only.
3. Put the settings in `kiln.toml`. One file, but prompts and scripts do not fit in it.

The two-phase split (this design, then Bazel) was chosen over doing both at once, and over moving files only.

## Design

### The folder

The Kiln repository holds `factory/cityloom/`:

| File | From | Used by |
|---|---|---|
| `config.json` | CityLoom `14399bb4^` | every loop |
| `agents/*.md` | CityLoom `14399bb4^` | each station |
| `scripts/batch.py` | CityLoom `main`, plus `conflicts` and `past-conflict` from Kiln's copy | merge |
| `scripts/app_token.py` | CityLoom `main` | merge |

`kiln.toml` names it per repository:

```toml
[[products.repos]]
repo = "landovskis/cityloom"
factory_dir = "/Users/alex/src/forge/kiln/factory/cityloom"
```

Without a `[workspace]`, a top-level `factory_dir` names it.

- `factory_dir` is an absolute path. A loop is refused, naming the key, when it is missing or unreadable.
- There is no fallback to the served repository. An old `.claude/factory/` left in a checkout is ignored.
- The folder must lie outside every checkout the workspace holds, so that no branch under work can change what Kiln
  reads or runs.

`.github/issue-flow.json` stays where it is: it is CityLoom's description of its App, its run and evidence commands and
its deploy workflow, and CityLoom still keeps it.

### Scripts

CityLoom's `scripts/batch.py` cannot be used as it is: merge calls `batch.py conflicts`, which it does not have. Kiln's
`scripts/factory/batch.py` reads the version from `Cargo.toml`, which is gone. So the folder's copy is CityLoom's (the
version line in `version.bzl`) with the missing commands added.

Both scripts take the served repository's main checkout from their working directory, not from their own path.
`batch.py` imports `ci_changes` from that checkout's `scripts/ci/`, never from the worktree under test.

`scripts/factory/` stays as it is for the gates until phase 2.

### Merge under Bazel

Merge itself assumes Cargo, so it changes now (it would stop every batch otherwise, and a dry run would not show it):

- The only version file is `version.bzl`, and its line is `VERSION = "x.y.z"`. The check that the working tree holds
  nothing but the version change, and the commit of it, follow.
- The `cargo update` after `batch.py bump` goes.
- The local run is the one CityLoom's `.claude/agents/integrate.md` gives: `just test-host --config=ci`, then
  `just test-wasm --config=ci`, then `just format-check`. `--config=ci` makes a warning fail, which `RUSTFLAGS` did under
  Cargo and Bazel ignores.
- The token comes from `app_token.py` instead of `factory.py token`.

Telling a red batch from a broken setup stays as it is: CityLoom's `.bazelrc` prints a failing test's log
(`test_output=errors`), with the same `test result: FAILED`, `panicked at` and `error[E…]` lines merge already reads.
A captured Bazel failure is added as a test fixture to prove it.

### Prompts

The prompts are copied as they were. Only `triage.md` is edited now: it pointed at the removed
`.claude/factory/README.md` for the three flows, so that text moves into the prompt, and its `gate.py` mentions are
restated as the rule they stand for. The other prompts are revised in phase 2 with the gates they describe.

### Loops after the change

`deploy`, `merge` and `intake` enabled; `plan`, `implement` and `ideate` disabled in `kiln.toml`. Intake then triages
issues and labels them; feasible ones wait in progress for phase 2. They count against the in-flight limit of 5, so
intake stops taking when five wait.

## Testing

Test-first. New tests: the loader reads from `factory_dir`; a missing or relative `factory_dir`, or one inside a
checkout, is refused; a `.claude/factory/config.json` in the served checkout is ignored; triage reads its prompt from
the folder; merge runs the folder's scripts with the main checkout as working directory; `batch.py` handles the
`version.bzl` line in `merge`, `level`, `bump` and `conflicts`; merge commits `version.bzl` alone, runs the three
recipes, runs no `cargo`, and reads a captured Bazel failure as red. Then `just check`, and a live `merge once --dry-run`
and daemon run against CityLoom's `main`.

## Left to the builder

Names of internal types and how `factory_dir` reaches each caller.
