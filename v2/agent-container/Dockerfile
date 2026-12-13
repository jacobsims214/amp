# AMP agent container (#6287, epic 258): amp-harness built from this repo's source, running
# `amp-harness serve` (the always-online daemon, #6284) on Ubuntu 24.04, the base NVIDIA OpenShell
# sandboxes use. Multi-arch: linux/arm64 and linux/amd64.
#
# Build (context is v2/, like every other image in the repo; the ignore file is
# agent-container/Dockerfile.dockerignore, which BuildKit picks up next to this Dockerfile):
#
#   cd v2
#   docker buildx build --platform linux/arm64 -f agent-container/Dockerfile \
#     --build-arg AMP_HARNESS_BUILD_COMMIT=$(git rev-parse --short HEAD) \
#     -t amp-agent:local --load .
#
# Configuration is environment variables only: agent-container/entrypoint.sh validates them (a
# missing one fails fast with its name, exit 64), writes config.toml and the workspace's .amp.json,
# optionally clones GIT_REPO_URL, and execs `amp-harness serve`. Its header has the full table.
#
# Run (stop grace: the daemon bounds its own wind-down by AMP_HARNESS_STOP_TIMEOUT, plus ~2 s, so
# give the container a few seconds more; the image default of 7 fits Docker's default 10 s):
#
#   docker run -d --name amp-agent --stop-timeout 30 -e AMP_HARNESS_STOP_TIMEOUT=25 \
#     -e AMP_URL=https://amp.example.com -e AMP_PROJECT_ID=2 \
#     -v ./secrets/amp_agent_token:/run/secrets/amp_agent_token:ro \
#     -e AMP_AGENT_TOKEN_FILE=/run/secrets/amp_agent_token \
#     -v ./secrets/openrouter_api_key:/run/secrets/openrouter_api_key:ro \
#     -e OPENROUTER_API_KEY_FILE=/run/secrets/openrouter_api_key \
#     -e GIT_REPO_URL=https://github.com/org/repo.git \
#     -v ./secrets/gh_token:/run/secrets/gh_token:ro -e GH_TOKEN_FILE=/run/secrets/gh_token \
#     -v amp-agent-state:/data/state -v amp-agent-work:/workspace amp-agent:local
#
# Secrets go in as mounted files (*_FILE), never `-e NAME=secret`: an -e value stays readable in
# /proc/1/environ by the agent's own tool calls. See agent-container/README.md.
#
# Corporate / VPN CAs: drop *.pem / *.crt into v2/certs/ (gitignored) before building; they are
# trusted in both stages, as in amp-api/Dockerfile.

ARG RUST_VERSION=1.98.1
ARG NODE_VERSION=22
ARG GO_VERSION=1.25
# Docker client only (#6447): the CLI and its compose and buildx plugins. The daemon is not in this
# image; it runs in a sidecar the chart adds, and the chart sets DOCKER_HOST to reach it.
ARG DOCKER_CLI_VERSION=29.10.0
ARG DOCKER_BUILDX_VERSION=0.39.1
ARG DOCKER_COMPOSE_VERSION=v5.8.1
# Browser testing (#6449): the Playwright MCP server, pinned. It depends on an exact Playwright
# (0.0.86 -> playwright 1.66.0-alpha-2026-11-18, Chromium 159 / revision 1255), and the browser
# baked in below is the one that Playwright expects. Bump this ARG and rebuild; nothing else.
ARG PLAYWRIGHT_MCP_VERSION=0.0.86

# Toolchain sources: copied into the runtime instead of installed from the network, so each is a
# pinned, checksummed image layer for the target platform.
FROM node:${NODE_VERSION}-bookworm-slim AS node
FROM golang:${GO_VERSION}-bookworm AS go
# Static binaries from Docker's own multi-arch images: no apt repo or signing key to manage, and no
# dockerd or containerd comes along with them.
FROM docker:${DOCKER_CLI_VERSION}-cli AS docker-cli
FROM docker/buildx-bin:${DOCKER_BUILDX_VERSION} AS docker-buildx
FROM docker/compose-bin:${DOCKER_COMPOSE_VERSION} AS docker-compose

# ---------------------------------------------------------------------------------------------
# Builder: Debian bookworm (glibc 2.36). Its binary runs on Ubuntu 24.04 (glibc 2.39), and the
# harness needs glibc >= 2.35 anyway (install.sh refuses musl).
FROM rust:${RUST_VERSION}-bookworm AS builder
ARG RUST_VERSION
ARG TARGETPLATFORM
# build.rs stamps `amp-harness --version` from git; the build context has no .git, so pass it in.
ARG AMP_HARNESS_BUILD_COMMIT=unknown
ENV AMP_HARNESS_BUILD_COMMIT=${AMP_HARNESS_BUILD_COMMIT} \
    # Use the image's toolchain as-is: rust-toolchain.toml would otherwise ask rustup for
    # clippy/rustfmt, which a release build doesn't need.
    RUSTUP_TOOLCHAIN=${RUST_VERSION} \
    CARGO_TARGET_DIR=/build/target \
    CARGO_TERM_COLOR=never
COPY certs/ /tmp/certs/
RUN cat /tmp/certs/*.pem /tmp/certs/*.crt > /usr/local/share/ca-certificates/custom.crt 2>/dev/null || true; \
    update-ca-certificates \
    && apt-get update \
    && apt-get install -y --no-install-recommends cmake clang \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build/harness
COPY harness/ ./
# The cargo registry and target dir are BuildKit cache mounts, so a rebuild after a source change
# only recompiles the workspace crates. The binary is copied out of the cache mount in the same step.
RUN --mount=type=cache,id=amp-agent-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=amp-agent-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=amp-agent-target-${TARGETPLATFORM},target=/build/target \
    cargo build --release --locked -p amp-harness \
    && install -D -m 0755 /build/target/release/amp-harness /out/amp-harness

# ---------------------------------------------------------------------------------------------
# Runtime: Ubuntu 24.04 with what agents reach for through the bash tool.
FROM ubuntu:24.04 AS runtime

ARG AGENT_UID=1000
ARG AGENT_GID=1000

COPY certs/ /tmp/certs/
# bash, git and sh are what the harness itself spawns; tini reaps the processes agents' bash tool
# leaves behind and forwards SIGTERM; the rest are tools agents commonly use. gh is Ubuntu's package.
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        bash ca-certificates curl git gh openssh-client tini jq less procps \
        python3 python3-venv python3-pip make xz-utils unzip \
    && (cat /tmp/certs/*.pem /tmp/certs/*.crt > /usr/local/share/ca-certificates/custom.crt 2>/dev/null || true) \
    && update-ca-certificates \
    && rm -rf /var/lib/apt/lists/* /tmp/certs \
    # Ubuntu 24.04 ships a uid 1000 `ubuntu` user; replace it with `agent`.
    && (userdel -r ubuntu 2>/dev/null || true) \
    && groupadd -g "${AGENT_GID}" agent \
    && useradd -m -u "${AGENT_UID}" -g agent -s /bin/bash agent \
    && mkdir -p /workspace /data/state /data/config /etc/amp-harness \
    && chown -R agent:agent /workspace /data

# Node LTS (with npm/npx, for stdio MCP servers) and Go.
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
COPY --from=go /usr/local/go /usr/local/go
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx \
    && ln -s ../lib/node_modules/corepack/dist/corepack.js /usr/local/bin/corepack

# Docker CLI with the compose and buildx plugins, in the system plugin directory the CLI searches,
# so `docker compose` and `docker buildx` work for any user without a ~/.docker. No daemon here:
# DOCKER_HOST (set by the deployment) points the CLI at the sidecar's socket.
COPY --from=docker-cli /usr/local/bin/docker /usr/local/bin/docker
COPY --from=docker-buildx /buildx /usr/local/libexec/docker/cli-plugins/docker-buildx
COPY --from=docker-compose /docker-compose /usr/local/libexec/docker/cli-plugins/docker-compose

# Playwright MCP server and Chromium (#6449), installed at build time: the runtime is non-root with
# capabilities dropped and an ephemeral home, so nothing can be downloaded or apt-installed later.
# - `playwright-mcp` is the MCP server (stdio by default). Headless Chromium needs
#   `--headless --browser chromium --no-sandbox`: the default browser is the Google Chrome
#   channel, which this image doesn't have (and which has no linux/arm64 build). Playwright
#   already launches Chromium unsandboxed by default; pass --no-sandbox anyway so the intent is
#   explicit, since Chromium's sandbox can't start without the user namespaces a restricted pod
#   doesn't get. With --browser chromium the server runs the full Chromium (chromium-1255), not
#   the headless shell. It writes snapshots to ./.playwright-mcp unless --output-dir is given.
# - `playwright` is the CLI from the same nested package, so it and the MCP server share one
#   Playwright version and one browser revision. A project's own @playwright/test must be that
#   version to reuse these browsers; any other version would need a download it can't do.
# - `install --with-deps chromium` adds Chromium and its headless shell (both have linux/amd64
#   and linux/arm64 builds) plus the apt packages they need, into /ms-playwright, world-readable.
#   Both are needed: the MCP server runs the full Chromium, while a plain headless
#   `chromium.launch()` in an agent's script runs the headless shell. Together they add ~450 MB
#   compressed to the image (measured on linux/arm64).
# This sits before the harness binary on purpose: it is the image's largest layer and changes
# only with PLAYWRIGHT_MCP_VERSION, so a harness rebuild doesn't re-push it.
ARG PLAYWRIGHT_MCP_VERSION
ENV PLAYWRIGHT_BROWSERS_PATH=/ms-playwright
RUN npm install -g --no-fund --no-audit "@playwright/mcp@${PLAYWRIGHT_MCP_VERSION}" \
    && ln -s ../lib/node_modules/@playwright/mcp/node_modules/playwright/cli.js /usr/local/bin/playwright \
    && apt-get update \
    && playwright install --with-deps chromium \
    && rm -rf /var/lib/apt/lists/* /root/.npm /tmp/* \
    && chmod -R a+rX /ms-playwright \
    && playwright-mcp --version && playwright --version

COPY --from=builder /out/amp-harness /usr/local/bin/amp-harness
# Validates the env-only configuration, writes config.toml and execs `amp-harness serve` (#6288).
# Its header documents every variable.
COPY --chmod=0755 agent-container/entrypoint.sh /usr/local/bin/amp-agent-entrypoint
# Ahead of /usr/bin/gh on PATH: gives gh the GH_TOKEN_FILE token for that one process.
COPY --chmod=0755 agent-container/gh /usr/local/bin/gh
# The global AGENTS.md (dev-environment facts: the Docker sidecar, the Playwright MCP server). The
# entrypoint installs it as $XDG_CONFIG_HOME/amp-harness/AGENTS.md only when that environment is
# present (DOCKER_HOST set, or an [mcp.playwright] table configured), and never over a mounted one.
COPY --chmod=0644 agent-container/AGENTS.md /etc/amp-harness/AGENTS.md

# Config and state live under /data; state is a volume so a restart or a recreate resumes the same
# chat and remote session (remote-daemon.json) under the same harness key and approved browsers
# (remote-harness-key.json, remote-devices.json; #6352). /data/config is regenerated on every start
# and need not persist. No keychain in a container: credentials go to a file.
ENV HOME=/home/agent \
    XDG_STATE_HOME=/data/state \
    XDG_CONFIG_HOME=/data/config \
    AMP_CREDENTIAL_STORE=file \
    AMP_HARNESS_KEYCHAIN_PROMPTS=never \
    # Wind-down can take AMP_HARNESS_STOP_TIMEOUT + ~2 s; 7 fits Docker's default 10 s stop
    # grace. Run with --stop-timeout 30 (compose: stop_grace_period: 30s) and
    # AMP_HARNESS_STOP_TIMEOUT=25 to give workers more time.
    AMP_HARNESS_STOP_TIMEOUT=7 \
    PATH=/home/agent/go/bin:/usr/local/go/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    LANG=C.UTF-8

USER agent
WORKDIR /workspace
# /workspace is deliberately not a VOLUME: OpenShell's Docker driver uses the WORKDIR as the
# sandbox workspace and refuses an image whose declared volume masks it ("image-declared volume
# '/workspace' masks OCI WorkingDir", #6291). With plain Docker, mount it: -v work:/workspace.
VOLUME ["/data/state"]

# The daemon handles SIGTERM itself (checkpoint, cancel workers, suspend remote, exit 0).
STOPSIGNAL SIGTERM
# Healthy only once ready and linked to the relay with a status file < 45 s old; start-period
# covers the first registration. This is for Docker's health status only: it reports unhealthy
# during an AMP or relay outage, so don't use `serve --health` as a Kubernetes liveness probe
# (restarts would not fix an outage); it suits a readiness probe.
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["amp-harness", "serve", "--health"]

# tini is PID 1: amp-harness as PID 1 would not reap the processes tool calls leave behind. The
# entrypoint script execs amp-harness, so the daemon is tini's direct child and gets SIGTERM.
# `docker run IMAGE --version` (any first argument other than `serve`) goes straight to
# amp-harness without validation.
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/amp-agent-entrypoint"]
CMD ["serve"]
