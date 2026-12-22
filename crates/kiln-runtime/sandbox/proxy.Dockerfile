# The credential proxy's image (`kiln-runtime proxy`): a Linux build of kiln-runtime and the CA certificates, nothing
# else. Built by build-proxy-image.sh from a commit of this repository, which it hands over as the build context (only
# the tracked Cargo.toml, Cargo.lock and crates/ of that commit) and as KILN_COMMIT, the version the proxy reports.
#
#   git archive HEAD Cargo.toml Cargo.lock crates | docker build --build-arg KILN_COMMIT=<commit> \
#       -f crates/kiln-runtime/sandbox/proxy.Dockerfile -t kiln-proxy:<commit> -
FROM rust:1.100.1-trixie AS builder

ARG KILN_COMMIT
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN test -n "$KILN_COMMIT" \
 && KILN_COMMIT="$KILN_COMMIT" cargo build --release --locked -p kiln-runtime --bin kiln-runtime

FROM debian:trixie-slim

ARG KILN_COMMIT
# No kiln.role: that label is how Kiln knows a sandbox.
LABEL kiln.version=$KILN_COMMIT
RUN apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin kiln-proxy
COPY --from=builder /src/target/release/kiln-runtime /usr/local/bin/kiln-runtime
# The proxy needs no privilege: its ports are above 1024. Numeric, so a runtime can tell it is not root.
USER 10001:10001
EXPOSE 3128 3129 3130
ENTRYPOINT ["kiln-runtime"]
