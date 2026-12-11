FROM rust:1.97.0-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends protobuf-compiler libprotobuf-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY protos/ protos/
COPY migrations/ migrations/
COPY crates/indexer/Cargo.toml crates/indexer/
COPY crates/indexer/build.rs crates/indexer/
COPY crates/indexer/fixtures/ crates/indexer/fixtures/
COPY crates/indexer/src/ crates/indexer/src/
WORKDIR /build/crates/indexer
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target,sharing=locked \
    cargo build --locked --release --package asi-chain-indexer --bin asi-chain-indexer && \
    install -m 0755 /build/target/release/asi-chain-indexer /usr/local/bin/asi-chain-indexer

FROM debian:bookworm-slim AS runtime
COPY --from=builder /usr/local/bin/asi-chain-indexer /usr/local/bin/
USER 65532:65532
EXPOSE 9090
HEALTHCHECK --interval=30s --timeout=10s --start-period=5s --retries=3 \
    CMD ["asi-chain-indexer", "--healthcheck"]
ENTRYPOINT ["asi-chain-indexer"]
