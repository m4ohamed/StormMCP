# Stage 1: Build both storm-mcp (core) and storm-cloud (gateway)
FROM rust:1.90-slim-bookworm AS builder
WORKDIR /build

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config build-essential \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml ./
COPY crates ./crates

RUN cargo build --release --bin storm-mcp \
    && cargo build --release --manifest-path crates/storm-cloud/Cargo.toml

# Stage 2: Minimal runtime image (~50 MB) for Render Free (512 MB RAM)
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    git ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 10001 storm

COPY --from=builder /build/target/release/storm-mcp /usr/local/bin/storm-mcp
COPY --from=builder /build/crates/storm-cloud/target/release/storm-cloud /usr/local/bin/storm-cloud

USER storm
ENV PORT=8080 \
    STORM_MCP_BIN=/usr/local/bin/storm-mcp \
    WORKSPACE_BASE_DIR=/tmp/storm-cloud \
    MAX_ACTIVE_SESSIONS=4 \
    SESSION_TTL_SECS=900

EXPOSE 8080
CMD ["/usr/local/bin/storm-cloud"]
