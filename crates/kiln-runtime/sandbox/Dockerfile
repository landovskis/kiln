# The toolchain image of every Kiln sandbox container (stations and gates): Debian plus Bazel, the C toolchain, the tools
# the gates run, Claude Code, Node and Chromium (and procps, whose pkill and pgrep Kiln stops a station's processes with).
# Bazel fetches the compilers and crates itself. It holds no database server (the shared Postgres is its own container) and no
# user: Kiln creates uid 2001 at run time and picks the user per `docker exec --user`, so the default user stays root.
# Built by build-image.sh; its tag goes in [sandbox] image.
#
#   docker build --platform linux/amd64 --build-arg BAZEL_VERSION=<the main checkout's .bazelversion> \
#     --build-arg PLAYWRIGHT_VERSION=<its pnpm-lock.yaml> -t kiln-toolchain:<n> .
FROM debian:trixie-slim

ARG BAZEL_VERSION
ARG PLAYWRIGHT_VERSION
ENV DEBIAN_FRONTEND=noninteractive \
    PLAYWRIGHT_BROWSERS_PATH=/opt/kiln/browsers

RUN apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends nodejs npm just postgresql-client ca-certificates curl git python3 lsof procps build-essential pkg-config libssl-dev \
 && rm -rf /var/lib/apt/lists/*

# Bazel: each release Kiln builds with is pinned here by its sha256. Another version or architecture gets its line only
# with a hash checked against the release's own. provision.sh compares the version with main's .bazelversion.
RUN arch="$(dpkg --print-architecture)" \
 && case "$arch/$BAZEL_VERSION" in \
      amd64/9.4.0) release=bazel-9.4.0-linux-x86_64 sum=f7d70d1e2a3d34957b5dfe9c6af5951d86067c3ae0da424bbd8418c01fad7685 ;; \
      arm64/9.4.0) release=bazel-9.4.0-linux-arm64 sum=5d9b8944bccfe51e6de6926299f3f66a7032d02fd8c946a91caf9f3969ed18f1 ;; \
      *) echo "Dockerfile: no pinned sha256 of Bazel '$BAZEL_VERSION' for $arch; add one" >&2; exit 1 ;; \
    esac \
 && curl -fsSLo /usr/local/bin/bazel "https://github.com/bazelbuild/bazel/releases/download/$BAZEL_VERSION/$release" \
 && echo "$sum  /usr/local/bin/bazel" | sha256sum -c - \
 && chmod 755 /usr/local/bin/bazel \
 && mkdir -p /opt/kiln && echo "$BAZEL_VERSION" > /opt/kiln/bazel-version

# Chromium for Playwright, of the version the main checkout pins: each Playwright starts only its own build of the browser.
RUN test -n "$PLAYWRIGHT_VERSION" \
 && npx --yes "playwright@$PLAYWRIGHT_VERSION" install --with-deps chromium && chmod -R a+rX /opt/kiln/browsers \
 && echo "$PLAYWRIGHT_VERSION" > /opt/kiln/playwright-version \
 && rm -rf /var/lib/apt/lists/* /root/.npm

# Claude Code, for the stations.
RUN npm install -g @anthropic-ai/claude-code && rm -rf /root/.npm
