# Common operations. `just` lists them.

[private]
default:
    @just --list

# Every test of the workspace.
test:
    cargo test --workspace

# Clippy over every target; a warning fails.
lint:
    cargo clippy --all-targets -- -D warnings

# Build the GUI's front end into crates/kiln-gui/dist (needs trunk).
build-gui:
    ./scripts/build-gui.sh

# Format the Rust code.
format:
    cargo fmt --all

# Only check the formatting, as CI does.
format-check:
    cargo fmt --all --check

# Everything.
check: format-check lint test build-gui
