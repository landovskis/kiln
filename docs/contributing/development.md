# Development

## Recipes

`just` lists the recipes.

| Recipe | What it does |
| --- | --- |
| `just build` | `cargo build --workspace`. |
| `just test` | The Rust tests, and pytest for the factory folder's scripts (through `uv`). |
| `just lint` | Clippy and ruff; a warning fails. |
| `just format`, `just format-check` | rustfmt and ruff. |
| `just build-wasm` | Type-checks the workbench's wasm-only code. |
| `just build-workbench` | Builds the workbench's page with `trunk`. |
| `just check` | Format check, lint, tests and both front-end builds, and this site. |
| `just mutants`, `just mutants-rules` | cargo-mutants on `kiln-core` and on the loops' rules; slow. |
| `just policy-test` | The sandbox policy's OPA tests, in Docker. |
| `just diagrams` | Renders `docs/diagrams/*.puml` to SVG (needs `plantuml`). |
| `just docs` | Serves this site with live reload. |
| `just build-docs` | Builds this site; a broken link or anchor fails. |

On a Mac whose default rustup host is x86_64, set `RUSTUP_TOOLCHAIN=stable-aarch64-apple-darwin`.

CI (`.github/workflows/ci.yml`) runs the same recipes with `RUSTFLAGS=-D warnings`.

## Tests

- Work test-first: write the failing test, then the code.
- Tests that read the served repository's own files run when `CITYLOOM_ROOT` names a checkout of it, and are skipped
  otherwise.
- The live sandbox tests run on real Docker with a made-up key:
  `cargo test -p kiln-runtime -- --ignored --test-threads 1`. Stop the daemon first and remove `kiln-proxy` and
  `kiln-postgres` (`docker rm -f`).
- Some tests read the documentation (`docs/guide/workbench.md`, `docs/guide/upgrading.md`) and the example configuration,
  so run `just test` after editing those.
- After renaming or moving a checkout run `cargo clean`: built tests remember the old path.

## Documentation

The pages are the Markdown files in `docs/`; the Docusaurus project that builds them is `website/` (Node 20 or newer).

- `.md` files are CommonMark, so `<placeholders>` need no escaping.
- Link between pages with relative `.md` paths, so that the links also work on GitHub.
- A new page needs an entry in `website/sidebars.js`.
- `docs/superpowers/` holds dated designs and plans. It is not part of the site; do not link to it from a page.
- A push to `main` publishes the site to <https://landovskis.github.io/kiln/> (`.github/workflows/static.yml`).
