# Kiln

Kiln is the software factory's coordinator, written in Rust, with the gates around it.

- [The coordinator's guide](docs/coordinator.md): set up, run, configure.

## Commands

`just` lists the recipes; `just check` runs every check.

## Layout

| Path | What it holds |
| --- | --- |
| `crates/` | The workspace's crates |
| `scripts/` | `build-workbench.sh`, and the factory's Python gates and settings (`factory/`) |
| `deploy/` | Example configuration: Kiln's TOML, launchd jobs, the Cloudflare tunnel |
| `docs/` | The coordinator's guide, designs and plans |
