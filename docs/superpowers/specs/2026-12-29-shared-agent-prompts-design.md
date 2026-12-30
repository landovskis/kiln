# Shared station prompts with per-repository overrides

## Intent

The station prompts are common to all products, so they must not live inside one product's factory folder. A product
may still replace any one of them.

## Goals

- One shared folder of prompts that every served repository reads.
- A repository replaces a prompt by having a file of the same name in its own factory folder.
- CityLoom's factory folder moves to `crates/kiln-runtime/factory/cityloom/`.

## Not in this change

- Making the prompt text generic. The prompts still name CityLoom, its Bazel targets and its slice rules, so a second
  product has to replace them until that is done. It is the next step.
- Merging prompts: an override replaces the whole file.

## Approaches

| Approach | Trade-off |
| --- | --- |
| A config key for the shared folder, no overrides | Smallest, but no product can differ |
| Prompts compiled into Kiln | Nothing to configure; every prompt edit needs a rebuild |
| **Shared folder plus overrides (chosen)** | A product can differ where it must; one more lookup step |

Alex chose the third.

## Design

Layout:

```
crates/kiln-runtime/factory/
  agents/            the shared prompts (all 12, moved from cityloom/agents/)
  cityloom/
    config.json
    scripts/
    agents/          only if CityLoom replaces a prompt; none today
```

Configuration: a new top-level `agents_dir` in `kiln.toml`, one for all repositories, with or without a `[workspace]`.
It is checked as `factory_dir` is: absolute, an existing folder, outside every checkout, no symbolic links.

Lookup of the prompt `<name>.md`, the same for every station, the planner, triage and ideate:

1. `<factory_dir>/agents/<name>.md`, if it exists.
2. Otherwise `<agents_dir>/<name>.md`.

An override that exists but cannot be read is an error; Kiln does not fall back to the shared one. When neither has the
prompt, the error names both paths.

`agents_dir` is optional. Without it Kiln reads `<factory_dir>/agents/` only, as today, so another installation's
configuration keeps working.

Overrides belong to a factory folder, which is per repository. A product with several repositories replaces a prompt
for all of them by pointing them at one factory folder.

## Effect on a running installation

`kiln.toml` needs the new `factory_dir` path and an `agents_dir` line:

```toml
agents_dir = "<kiln checkout>/crates/kiln-runtime/factory/agents"
factory_dir = "<kiln checkout>/crates/kiln-runtime/factory/cityloom"
```

The operator makes this edit when the change is pulled.

## Left to the builder

- Test-first, as the repository requires.
- One lookup function used by all the read sites.
- `scripts/test_prompts.py` checks the shared prompts.
- The documentation and `deploy/kiln.example.toml` describe `agents_dir` and the lookup order.
