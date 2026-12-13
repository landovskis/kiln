# The toolchain image of Treadle's provisioned sandboxes (the gate, the test-writer and the implementer): sbx's own claude
# image, plus what provision.sh used to install at run time and cannot, since only the registries are reachable then.
# Built by build-image.sh; the tag goes in [implement.gate_sandbox] template.
#
#   docker build --build-arg WASM_BINDGEN_VERSION=<the main checkout's Cargo.lock> -t treadle-toolchain:<n> .
FROM docker.io/sbx/claude:latest

ARG WASM_BINDGEN_VERSION
ARG MUTANTS_VERSION=27.1.0
USER root
ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/opt/treadle/rustup \
    CARGO_HOME=/opt/treadle/rustup-cargo \
    PLAYWRIGHT_BROWSERS_PATH=/opt/treadle/browsers

RUN test -n "$WASM_BINDGEN_VERSION" \
 && apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends nodejs npm postgresql postgresql-client ca-certificates curl git python3 lsof build-essential pkg-config libssl-dev \
 && rm -rf /var/lib/apt/lists/* \
 && (getent passwd postgres >/dev/null || useradd -r -m -d /var/lib/postgresql -s /bin/sh postgres)

# Rust: the stable toolchain with what the gates use, at a place every user can read.
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain stable \
      --component rustfmt --component clippy --target wasm32-unknown-unknown \
 && for tool in rustup cargo rustc rustfmt cargo-clippy clippy-driver; do ln -sf /opt/treadle/rustup-cargo/bin/$tool /usr/local/bin/$tool; done \
 && chmod -R a+rX /opt/treadle/rustup /opt/treadle/rustup-cargo

# The tools provision.sh links: the versions the main checkout pins.
RUN mkdir -p /opt/treadle/tools \
 && cargo install wasm-bindgen-cli --version "$WASM_BINDGEN_VERSION" --locked --root /opt/treadle/tools \
 && cargo install cargo-mutants --version "$MUTANTS_VERSION" --locked --root /opt/treadle/tools \
 && cargo install just --locked --root /opt/treadle/tools \
 && ln -sf /opt/treadle/tools/bin/wasm-bindgen /opt/treadle/tools/bin/just /usr/local/bin/ \
 && chmod -R a+rX /opt/treadle/tools \
 && rm -rf /opt/treadle/rustup-cargo/registry /opt/treadle/rustup-cargo/git

# Chromium for Playwright.
RUN npx --yes playwright@latest install --with-deps chromium && chmod -R a+rX /opt/treadle/browsers \
 && rm -rf /var/lib/apt/lists/* /root/.npm

USER 1000
