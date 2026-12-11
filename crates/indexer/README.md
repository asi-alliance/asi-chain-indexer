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
| `schema` | Startup validation and the structural catalog used by `migrate baseline` |
| `migrate` | Embedded sqlx migrations: status, upgrade and baseline |
| `tasks` | Finality sweeps, validator/epoch/consensus maintenance, pending poll |
| `api` | Read endpoints, readiness, status, Prometheus exposition |
| `alerts` | Throttled Mattermost delivery and alert state |
| `coverage` | Pruned and degraded block accounting |
| `metrics` | Metric registry and in-process observations |

## Migrations

The crate embeds `../../migrations` at build time and applies it with the sqlx
migrator. The binary is the only migration artifact; the runtime image does not
copy SQL files.

```sh
DATABASE_URL=postgresql://indexer:indexer_pass@localhost:5432/asichain \
  target/release/asi-chain-indexer migrate upgrade
```

`migrate status` reports the current version, pending revisions, applied
revisions missing from the binary, modified applied files and dirty rows.
`migrate baseline` verifies the full public catalog against
`fixtures/schema-baseline.json` and records the baseline on an existing database
without replaying SQL. See [migrations/README.md](../../migrations/README.md).

## Tests

Unit and wire-profile tests run without external services. The PostgreSQL
transaction test and the migration tests create disposable databases, apply the
embedded baseline, and exercise transactional DAG commits and the migration
commands:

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
