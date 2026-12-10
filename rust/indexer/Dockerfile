FROM rust:1.97.0-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends protobuf-compiler libprotobuf-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY protos/ protos/
COPY rust/indexer/Cargo.toml rust/indexer/Cargo.lock rust/indexer/build.rs rust/indexer/
COPY rust/indexer/src/ rust/indexer/src/
WORKDIR /build/rust/indexer
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/rust/indexer/target,sharing=locked \
    cargo clean --locked --release --package asi-chain-indexer && \
    cargo build --locked --release --bin asi-chain-indexer && \
    install -m 0755 target/release/asi-chain-indexer /usr/local/bin/asi-chain-indexer

FROM debian:bookworm-slim AS runtime
COPY --from=builder /usr/local/bin/asi-chain-indexer /usr/local/bin/
USER 65532:65532
EXPOSE 9090
HEALTHCHECK --interval=30s --timeout=10s --start-period=5s --retries=3 \
    CMD ["asi-chain-indexer", "--healthcheck"]
ENTRYPOINT ["asi-chain-indexer"]
