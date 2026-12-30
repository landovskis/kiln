# Common operations. `just` lists them.

# The Python of factory/ runs through uv, with the interpreter the machine has: uv fetches none.
export UV_PYTHON_DOWNLOADS := "never"

[private]
default:
    @just --list

# Build every crate of the workspace.
build:
    cargo build --workspace

# Every test of the workspace and of the factory folder's scripts.
test:
    cargo test --workspace
    cd crates/kiln-runtime/factory/cityloom/scripts/testdata/checkout && PYTHONDONTWRITEBYTECODE=1 uv run --locked pytest -q ../..
    node --test crates/kiln-runtime/factory/cityloom/scripts/*.test.cjs

# kiln-core only: a file of another crate matches nothing here, so run `cargo mutants` itself for those.
# For one file: `just mutants -f crates/kiln-core/src/claude.rs`
# Plants bugs in kiln-core and lists those no test catches (needs cargo-mutants; slow).
mutants *args:
    cargo mutants -p kiln-core {{args}}

# The loops' rules in kiln-runtime, which `mutants` does not reach (slower still: every mutant runs the runtime's tests).
mutants-rules *args:
    cargo mutants -p kiln-runtime -f crates/kiln-runtime/src/deploy/rules.rs -f crates/kiln-runtime/src/merge/plan.rs -f crates/kiln-runtime/src/merge/bisect.rs -f crates/kiln-runtime/src/merge/gates.rs -f crates/kiln-runtime/src/merge/ci.rs -f crates/kiln-runtime/src/implement/rules.rs -f crates/kiln-runtime/src/implement/answers.rs -f crates/kiln-runtime/src/implement/text.rs -f crates/kiln-runtime/src/implement/code_answers.rs -f crates/kiln-runtime/src/implement/accept.rs -f crates/kiln-runtime/src/implement/accept_record.rs -f crates/kiln-runtime/src/implement/accept_verdict.rs -f crates/kiln-runtime/src/implement/pr_text.rs -f crates/kiln-runtime/src/implement/pr_text/owner.rs -f crates/kiln-runtime/src/implement/import_check.rs -f crates/kiln-runtime/src/implement/import_rules.rs -f crates/kiln-runtime/src/implement/rust_text.rs -f crates/kiln-runtime/src/intake/triage.rs -f crates/kiln-runtime/src/intake/intake_text.rs -f crates/kiln-runtime/src/intake/plan_approval.rs -f crates/kiln-runtime/src/intake/plan_check.rs -f crates/kiln-runtime/src/intake/plan_repo.rs -f crates/kiln-runtime/src/intake/queue_rules.rs -f crates/kiln-runtime/src/ideate/proposals.rs -f crates/kiln-runtime/src/explore/rules.rs -f crates/kiln-runtime/src/explore/answers.rs -f crates/kiln-runtime/src/explore/dedupe.rs -f crates/kiln-runtime/src/explore/file.rs -f crates/kiln-runtime/src/explore/verdicts.rs -f crates/kiln-runtime/src/feature/answers.rs -f crates/kiln-runtime/src/feature/failures.rs -f crates/kiln-runtime/src/feature/rules.rs -f crates/kiln-runtime/src/feature/text.rs -f crates/kiln-runtime/src/notify/rules.rs -f crates/kiln-runtime/src/metrics/rules.rs {{args}}

# Clippy over every target, and ruff over the Python; a warning fails.
lint:
    cargo clippy --all-targets --features kiln-workbench/test-support -- -D warnings
    uv run --locked ruff check

# Build the workbench's front end into crates/kiln-workbench/dist (needs trunk).
build-workbench:
    ./scripts/build-workbench.sh

# A type-check of the workbench's wasm-only code, which the host tests do not compile.
build-wasm:
    cargo build --target wasm32-unknown-unknown -p kiln-workbench --lib

# Format the Rust code, and the Python that pyproject.toml does not exclude.
format:
    cargo fmt --all
    uv run --locked ruff format

# Only check the formatting, as CI does.
format-check:
    cargo fmt --all --check
    uv run --locked ruff format --check

# Serve the documentation site with live reload.
docs: _docs-deps
    npm --prefix website start

# Build the documentation site into website/build; a broken link or anchor fails.
build-docs: _docs-deps
    npm --prefix website run build

[private]
_docs-deps:
    npm --prefix website ci --no-audit --no-fund

# Every check: format, lint, tests, both front-end builds and the documentation site.
check: format-check lint test build-wasm build-workbench build-docs

# Render the PlantUML diagrams in docs/diagrams to SVG beside their sources (needs plantuml).
# PlantUML quotes the whole font list as one family name, which no browser reads, so the quotes come off.
diagrams:
    plantuml -tsvg docs/diagrams/*.puml
    sed -i.bak -E "s|font-family=\"'([^\"]*)'\"|font-family=\"\\1\"|g" docs/diagrams/*.svg
    rm docs/diagrams/*.svg.bak

# The default sandbox policy's tests, run by OPA in a container.
policy-test:
    docker run --rm -v "$PWD/crates/kiln-runtime/sandbox/policy:/p:ro" openpolicyagent/opa:1.23.3 test /p -v
