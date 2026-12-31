# syntax=docker/dockerfile:1.7

# Multi-stage CPU image for mempalace-rs. The default command is the MCP server
# over stdio; pass any CLI subcommand after the image name for CLI use.

# Debian 13 provides the glibc 2.38+/GCC 13+ linkage floor required by the
# prebuilt ONNX Runtime archive used through fastembed/ort. The Rust 1 image
# tracks the same stable channel as the repository CI.
FROM rust:1-trixie AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        cmake \
        g++ \
        libssl-dev \
        perl \
        pkg-config \
    && rm -rf /var/lib/apt/lists/* \
    && ldd --version \
    && g++ --version \
    && rustc --version

WORKDIR /app
ENV HOME=/root

COPY Cargo.toml Cargo.lock build.rs ./
COPY benches ./benches
COPY scripts ./scripts
COPY assets ./assets
COPY src ./src

RUN cargo build --release --locked \
    --bin mempalace-rs \
    --bin mempalace-mcp \
    --bin mempalace-light-mcp \
    --bin download-model \
    && cargo run --release --locked --bin download-model

FROM debian:trixie-slim AS runtime

LABEL org.opencontainers.image.title="mempalace-rs" \
      org.opencontainers.image.description="Local-first AI memory: MCP server and CLI" \
      org.opencontainers.image.source="https://github.com/jxoesneon/mempalace-rs" \
      org.opencontainers.image.licenses="MIT"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libgomp1 libssl3t64 libstdc++6 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1001 mempalace \
    && useradd --uid 1001 --gid 1001 --home-dir /data --create-home mempalace

ENV HOME=/data \
    XDG_CONFIG_HOME=/data/.config \
    MEMPALACE_HOOKS_AUTO_SAVE=true \
    MEMPALACE_MODELS_DIR=/opt/mempalace/fastembed-cache

COPY --from=builder --chown=mempalace:mempalace /app/target/release/mempalace-rs /usr/local/bin/mempalace-rs
COPY --from=builder --chown=mempalace:mempalace /app/target/release/mempalace-mcp /usr/local/bin/mempalace-mcp
COPY --from=builder --chown=mempalace:mempalace /app/target/release/mempalace-light-mcp /usr/local/bin/mempalace-light-mcp
COPY --from=builder --chown=mempalace:mempalace /app/target/release/download-model /usr/local/bin/download-model
COPY --from=builder --chown=mempalace:mempalace /root/.fastembed_cache /opt/mempalace/fastembed-cache

RUN ln -s /usr/local/bin/mempalace-rs /usr/local/bin/mempalace

USER mempalace
WORKDIR /data
VOLUME ["/data"]

# Default to the stdio MCP server. Override the command for CLI usage, for
# example: docker run --rm -v mempalace-data:/data mempalace-rs search "query"
ENTRYPOINT ["/usr/local/bin/mempalace-rs"]
CMD ["mcp-server"]
