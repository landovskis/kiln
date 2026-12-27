# Common operations. `just` lists them.

[private]
default:
    @just --list

# Build every crate of the workspace.
build:
    cargo build --workspace

# Every test of the workspace.
test:
    cargo test --workspace

# kiln-core only: a file of another crate matches nothing here, so run `cargo mutants` itself for those.
# For one file: `just mutants -f crates/kiln-core/src/claude.rs`
# Plants bugs in kiln-core and lists those no test catches (needs cargo-mutants; slow).
mutants *args:
    cargo mutants -p kiln-core {{args}}

# Clippy over every target; a warning fails.
lint:
    cargo clippy --all-targets -- -D warnings

# Build the GUI's front end into crates/kiln-gui/dist (needs trunk).
build-gui:
    ./scripts/build-gui.sh

# A type-check of the GUI's wasm-only code, which the host tests do not compile.
build-wasm:
    cargo build --target wasm32-unknown-unknown -p kiln-gui

# Format the Rust code.
format:
    cargo fmt --all

# Only check the formatting, as CI does.
format-check:
    cargo fmt --all --check

# Every check: format, lint, tests and both GUI builds.
check: format-check lint test build-wasm build-gui

# The default sandbox policy's tests, run by OPA in a container.
policy-test:
    docker run --rm -v "$PWD/crates/kiln-runtime/sandbox/policy:/p:ro" openpolicyagent/opa:1.23.3 test /p -v
