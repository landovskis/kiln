# The toolchain image of Kiln's provisioned sandboxes (the gate, the test-writer and the implementer): sbx's own claude
# image, plus what provision.sh used to install at run time and cannot, since only the registries are reachable then.
# Built by build-image.sh; the tag goes in [implement.gate_sandbox] template.
#
#   docker build --build-arg WASM_BINDGEN_VERSION=<the main checkout's Cargo.lock> -t kiln-toolchain:<n> .
FROM docker.io/sbx/claude:latest

ARG WASM_BINDGEN_VERSION
ARG MUTANTS_VERSION=27.1.0
USER root
ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/opt/kiln/rustup \
    CARGO_HOME=/opt/kiln/rustup-cargo \
    PLAYWRIGHT_BROWSERS_PATH=/opt/kiln/browsers

RUN test -n "$WASM_BINDGEN_VERSION" \
 && apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends nodejs npm postgresql postgresql-client ca-certificates curl git python3 lsof build-essential pkg-config libssl-dev \
 && rm -rf /var/lib/apt/lists/* \
 && (getent passwd postgres >/dev/null || useradd -r -m -d /var/lib/postgresql -s /bin/sh postgres)

# Rust: the stable toolchain with what the gates use, at a place every user can read.
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain stable \
      --component rustfmt --component clippy --target wasm32-unknown-unknown \
 && for tool in rustup cargo rustc rustfmt cargo-clippy clippy-driver; do ln -sf /opt/kiln/rustup-cargo/bin/$tool /usr/local/bin/$tool; done \
 && chmod -R a+rX /opt/kiln/rustup /opt/kiln/rustup-cargo

# The tools provision.sh links: the versions the main checkout pins.
RUN mkdir -p /opt/kiln/tools \
 && cargo install wasm-bindgen-cli --version "$WASM_BINDGEN_VERSION" --locked --root /opt/kiln/tools \
 && cargo install cargo-mutants --version "$MUTANTS_VERSION" --locked --root /opt/kiln/tools \
 && cargo install just --locked --root /opt/kiln/tools \
 && ln -sf /opt/kiln/tools/bin/wasm-bindgen /opt/kiln/tools/bin/just /usr/local/bin/ \
 && chmod -R a+rX /opt/kiln/tools \
 && rm -rf /opt/kiln/rustup-cargo/registry /opt/kiln/rustup-cargo/git

# Chromium for Playwright.
RUN npx --yes playwright@latest install --with-deps chromium && chmod -R a+rX /opt/kiln/browsers \
 && rm -rf /var/lib/apt/lists/* /root/.npm

USER 1000
