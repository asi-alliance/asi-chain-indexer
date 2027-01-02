# asi-chain-indexer crate

The service binary. It owns the sync loop, replay parsing, ordered PostgreSQL
writes, finality sweeps, maintenance, REST API and Prometheus metrics.

See the [repository README](../../README.md) for the project overview, quick
start, API and operations. This file covers crate-level details.

## Build

Use the [workspace toolchain](../../rust-toolchain.toml) and run these commands
from the repository root.

```sh
cargo build --release --locked --package asi-chain-indexer
cargo test --release --locked --package asi-chain-indexer
target/release/asi-chain-indexer --help
```

[`build.rs`](build.rs) runs `protoc` on
[`DeployServiceV1.proto`](../../protos/uint256/DeployServiceV1.proto) and its
imports. The binary embeds one [`uint256` descriptor set](../../protos/README.md).
Set `PROTOC` to the compiler path or `PROTOC_INCLUDE` to an extra include
directory if needed. Rebuild the binary after changing the definitions.
Configure [token precision](../../docs/configuration.md#observer-and-protocol)
at runtime. The same binary supports 8 and 18 decimals.

## Module map

| Module | Responsibility |
| --- | --- |
| `main`, `cli`, `config` | Command dispatch, settings, writer lock and service startup |
| `sync` | Height traversal, prefetch, cursor advancement, restart, ancestor recovery |
| `node` | gRPC/HTTP observer client, `uint256` decoding and native precision check |
| `trace` | Replay report decoding and native transfer correlation |
| `replay` | Durable transfer workers, retry scheduling, requeue and coverage reporting |
| `storage` | Ordered transactions, lifecycle ledgers, finality, repair, genesis |
| `schema` | Startup validation and the structural catalog used by `migrate baseline` |
| `migrate` | Embedded sqlx revisions and the `status`, `upgrade` and `baseline` commands |
| `tasks` | Finality sweeps, validator/epoch/consensus maintenance, pending poll |
| `pending` | Merging validator snapshots and pending deploy height diagnostics |
| `api` | Read endpoints, readiness, status, Prometheus exposition |
| `alerts` | Throttled Mattermost delivery and alert state |
| `coverage` | Pruned and degraded block accounting |
| `metrics` | Metric registry and in-process observations |

## Migrations

[`src/migrate.rs`](src/migrate.rs) lists the SQL files embedded in the binary.
The writer validates its schema at startup. To initialize a fresh database,
run the migrator separately with an explicit `DATABASE_URL`.

```sh
DATABASE_URL=postgresql://indexer:indexer_pass@localhost:5432/asichain \
  target/release/asi-chain-indexer migrate upgrade
```

For an [existing database](../../migrations/README.md#existing-database), check
`migrate status` before an upgrade. Use `migrate baseline` only for an untracked
schema that matches [the baseline catalog](fixtures/schema-baseline.json).
It records that revision without replaying SQL. Apply the remaining revisions
with `migrate upgrade`.

## Tests

Unit and gRPC decoding tests run without external services. The ignored
PostgreSQL tests create disposable databases for transactional DAG commits,
replay, migrations and upgrades. Use a loopback address or Unix socket and a
local role with `CREATEDB`.

```sh
INDEXER_STORAGE_TEST_ADMIN_URL=postgres://postgres@127.0.0.1:5432/postgres \
  cargo test --release --locked -- --ignored
```

The [performance guide](../../docs/performance.md) lists the separate opt-in
benchmarks and their prerequisites.

## Container

Use the repository root as the [Dockerfile](Dockerfile) build context so the
builder can read the workspace manifest, lockfile, protocols, migrations and
crate files.

```sh
docker build -f crates/indexer/Dockerfile -t asi-chain-indexer-rust:local .
```

The Debian runtime image copies only the compiled binary from the builder and
runs as UID/GID 65532. Its health check calls `asi-chain-indexer --healthcheck`.
