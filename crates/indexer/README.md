# asi-chain-indexer crate

The service binary. It owns the sync loop, replay parsing, ordered PostgreSQL
writes, finality sweeps, maintenance, REST API and Prometheus metrics.

See the [repository README](../../README.md) for the project overview, quick
start, API and operations. This file covers crate-level details.

## Build

From the repository root:

```sh
cargo build --release --locked --package asi-chain-indexer
cargo test --release --locked --package asi-chain-indexer
target/release/asi-chain-indexer --help
```

`build.rs` compiles `protos/` and `protos/uint256/` into descriptor sets with
`protoc`. Both wire profiles are embedded; `NODE_PROTOCOL_PROFILE` selects one at
runtime.

## Module map

| Module | Responsibility |
| --- | --- |
| `sync` | Height traversal, prefetch, cursor advancement, restart, ancestor recovery |
| `node` | gRPC/HTTP observer client, protocol profiles, native precision check |
| `trace` | Replay report decoding and native transfer correlation |
| `storage` | Ordered transactions, lifecycle ledgers, finality, repair, genesis |
| `schema` | Startup validation of the PostgreSQL objects the writer uses |
| `tasks` | Finality sweeps, validator/epoch/consensus maintenance, pending poll |
| `api` | Read endpoints, readiness, status, Prometheus exposition |
| `alerts` | Throttled Mattermost delivery and alert state |
| `coverage` | Pruned and degraded block accounting |
| `metrics` | Metric registry and in-process observations |

## Tests

Unit and wire-profile tests run without external services. The PostgreSQL
transaction test creates a disposable database, applies the schema snapshot from
`migrations/`, and exercises atomic block commits, DAG siblings and restore
semantics:

```sh
INDEXER_STORAGE_TEST_ADMIN_URL=postgres://postgres@127.0.0.1:5432/postgres \
  cargo test --release --locked -- --ignored
```

The admin URL must point at a loopback address or Unix socket and the role must
have `CREATEDB`.

## Container

The image builds from the repository root so it can copy the workspace manifest,
`protos/` and the crate:

```sh
docker build -f crates/indexer/Dockerfile -t asi-chain-indexer-rust:local .
```

The runtime stage contains only the compiled binary and runs as UID/GID 65532.
Its health check calls `asi-chain-indexer --healthcheck`.
