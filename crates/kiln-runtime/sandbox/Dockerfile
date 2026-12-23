# The toolchain image of every Kiln sandbox container (stations and gates): Debian plus the Rust toolchain, the tools the
# gates run, Claude Code, Node and Chromium (and procps, whose pkill and pgrep Kiln stops a station's processes with). It holds no database server (the shared Postgres is its own container) and no
# user: Kiln creates uid 2001 at run time and picks the user per `docker exec --user`, so the default user stays root.
# Built by build-image.sh; the tag is the default of [sandbox] image.
#
#   docker build --build-arg WASM_BINDGEN_VERSION=<the main checkout's Cargo.lock> \
#     --build-arg PLAYWRIGHT_VERSION=<its tests/e2e/package-lock.json> \
#     --build-arg RUST_VERSION=<its rust-toolchain.toml, or empty> -t kiln-toolchain:<n> .
FROM debian:trixie-slim

ARG WASM_BINDGEN_VERSION
ARG MUTANTS_VERSION=27.1.0
ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/opt/kiln/rustup \
    CARGO_HOME=/opt/kiln/rustup-cargo \
    PLAYWRIGHT_BROWSERS_PATH=/opt/kiln/browsers

RUN test -n "$WASM_BINDGEN_VERSION" \
 && apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends nodejs npm postgresql-client ca-certificates curl git python3 lsof procps build-essential pkg-config libssl-dev \
 && rm -rf /var/lib/apt/lists/*

# Rust: the stable toolchain with what the gates use, at a place every user can read.
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain stable \
      --component rustfmt --component clippy --target wasm32-unknown-unknown \
 && for tool in /opt/kiln/rustup-cargo/bin/*; do ln -sf "$tool" /usr/local/bin/; done \
 && chmod -R a+rX /opt/kiln/rustup /opt/kiln/rustup-cargo

# The tools provision.sh links: the versions the main checkout pins.
RUN mkdir -p /opt/kiln/tools \
 && cargo install wasm-bindgen-cli --version "$WASM_BINDGEN_VERSION" --locked --root /opt/kiln/tools \
 && cargo install cargo-mutants --version "$MUTANTS_VERSION" --locked --root /opt/kiln/tools \
 && cargo install just --locked --root /opt/kiln/tools \
 && ln -sf /opt/kiln/tools/bin/wasm-bindgen /opt/kiln/tools/bin/cargo-mutants /opt/kiln/tools/bin/just /usr/local/bin/ \
 && chmod -R a+rX /opt/kiln/tools \
 && rm -rf /opt/kiln/rustup-cargo/registry /opt/kiln/rustup-cargo/git

# Chromium for Playwright, of the version the main checkout pins: each Playwright starts only its own build of the browser.
ARG PLAYWRIGHT_VERSION
RUN test -n "$PLAYWRIGHT_VERSION" \
 && npx --yes "playwright@$PLAYWRIGHT_VERSION" install --with-deps chromium && chmod -R a+rX /opt/kiln/browsers \
 && echo "$PLAYWRIGHT_VERSION" > /opt/kiln/playwright-version \
 && rm -rf /var/lib/apt/lists/* /root/.npm

# The Rust the main checkout pins, if it does, next to the stable that Kiln's own fetch uses: rustup would download it at the
# first cargo command in the checkout, which a sandbox may not.
ARG RUST_VERSION
RUN test -z "$RUST_VERSION" \
 || { rustup toolchain install "$RUST_VERSION" --profile minimal --component rustfmt --component clippy --target wasm32-unknown-unknown \
 && chmod -R a+rX /opt/kiln/rustup; }

# Claude Code, for the stations.
RUN npm install -g @anthropic-ai/claude-code && rm -rf /root/.npm
