# Kiln

Kiln is the software factory's coordinator, written in Rust, with the gates around it.

The documentation is in [`docs/`](docs/intro.md); `just docs` serves it as a site.

- [Installation and set-up](docs/getting-started/installation.md)
- [Operator's guide](docs/guide/running.md)
- [Configuration](docs/reference/configuration.md) and [command line](docs/reference/cli.md)
- [Development](docs/contributing/development.md)

## Commands

`just` lists the recipes; `just check` runs every check.

## Layout

| Path | What it holds |
| --- | --- |
| `crates/` | The workspace's crates |
| `scripts/` | `build-workbench.sh`, and the factory's Python gates and settings (`factory/`) |
| `deploy/` | Example configuration: Kiln's TOML, launchd jobs, the Cloudflare tunnel |
| `docs/` | The documentation, and the designs and plans (`superpowers/`) |
| `website/` | The Docusaurus site over `docs/` |
