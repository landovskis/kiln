# CLAUDE.md

Kiln is the software factory's coordinator, a Rust workspace with the factory's Python gates beside it. It serves another
repository (CityLoom): paths such as `.claude/factory/...`, `.claude/skills/...` and `/opt/kiln/main/...` name files there,
not here.

Layout: every crate is in `crates/` (`kiln-runtime`, the loops' command and daemon; `kiln-core`, what any loop is built from; `kiln-api`, the types
the workbench's server and page share; `kiln-workbench`, the read-only view: its API, the `kiln-workbench` command and
the Leptos front end). The root `Cargo.toml` is only the workspace.
`crates/kiln-runtime/factory/agents/` holds the station prompts every product shares (`kiln.toml`'s `agents_dir`).
`crates/kiln-runtime/factory/cityloom/` is CityLoom's factory folder, which `factory_dir` names: `config.json`, the merge scripts
(`scripts/`, tested by `just test`) and, in an `agents/` of its own, any prompt it replaces.
`scripts/factory/` holds the Python gates; they expect to sit in the served repository's
`.claude/factory/`, do not run on their own here, and are still to be ported to Bazel.
`deploy/` holds example configuration, `docs/` the documentation (the operator's
guide is `docs/guide/`), which `website/` (Docusaurus) builds into a site.

## Commands

`just` lists the recipes.

```sh
just build         # cargo build --workspace
just test          # cargo test --workspace
just lint          # clippy, warnings fail
just mutants       # cargo-mutants on kiln-core: bugs no test catches; slow, not in CI or `just check`
just mutants-rules # the same on the loops' rules in kiln-runtime
just format        # rustfmt; `just format-check` only checks, as CI does
just build-wasm    # type-check of the workbench's wasm-only code
just build-workbench # trunk, into crates/kiln-workbench/dist
just build-docs    # the documentation site; broken links fail (`just docs` serves it)
just check         # format check, lint, tests, both front-end builds and the docs site
```

CI (`.github/workflows/ci.yml`) runs the same recipes with `RUSTFLAGS=-D warnings`, except `build` (clippy and the tests compile the crates already) and `build-workbench`: the trunk build is checked only by `just check`.

## Conventions

- `crates/kiln-runtime/src` is grouped by feature: see `crates/kiln-runtime/CLAUDE.md`.
- Tests that read the served repository's own files run when `CITYLOOM_ROOT` names a checkout of it, and are skipped
  otherwise.
- After renaming or moving a checkout run `cargo clean`: built tests remember the old path.
- Test-driven: write the failing test first.
