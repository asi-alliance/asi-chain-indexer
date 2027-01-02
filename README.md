# ASI Chain Indexer — Rust

[![CI (dev)](https://github.com/asi-alliance/asi-chain-indexer/actions/workflows/ci.yml/badge.svg?branch=dev)](https://github.com/asi-alliance/asi-chain-indexer/actions/workflows/ci.yml)
[![CI (main)](https://github.com/asi-alliance/asi-chain-indexer/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/asi-alliance/asi-chain-indexer/actions/workflows/ci.yml)
[![Rust 1.97.0](https://img.shields.io/badge/rust-1.97.0-orange)](rust-toolchain.toml)
[![PostgreSQL 18.6](https://img.shields.io/badge/postgresql-18.6-blue)](docker-compose.yml)
[![License: Apache 2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)

A standalone Indexer for ASI Chain observers. One binary reads blocks, deploys
and execution reports over gRPC and HTTP, commits them to the ASI Chain Indexer
PostgreSQL schema in order, and serves the read API and Prometheus metrics.

## Replay benchmark

Two clients repeatedly read `GET /api/blocks?limit=5` while the Indexer
processed a burst of 576 blocks, 544 deploys and 288 successful transfers.
The table shows the median of three runs per mode, including the median
of each run's HTTP p95.

| Replay mode | Block read p95 | Time to block cursor | Time to complete transfers | Transfers/s |
| --- | ---: | ---: | ---: | ---: |
| Synchronous (default) | 0.82 ms | 7.98 s | 8.00 s | 36.0 |
| 1 worker | 0.98 ms | 1.15 s | 10.41 s | 27.7 |
| 4 workers | 5.92 ms | 1.24 s | 2.78 s | 103.8 |

One worker advanced the block cursor first. Four workers finished transfer
processing fastest, with higher read latency. The [benchmark](docs/performance.md#burst-results)
uses in-memory blocks, a local observer with an 8 ms replay delay and
PostgreSQL 18.6. See [transfer page SQL measurements](docs/performance.md#transfer-pages)
for the separate `GET /api/transfers` query.

## Architecture

```text
┌──────────────────────────────────────────────────────────────┐
│ ASI Chain observer                                           │
│ finalized blocks, validator feed, replay reports             │
└───────────────────────────┬──────────────────────────────────┘
                            │ gRPC + HTTP (read-only)
┌───────────────────────────▼──────────────────────────────────┐
│ asi-chain-indexer (this repository)                          │
│                                                              │
│  sync loop ─ prefetch ─ replay parser ─ ordered transactions │
│  finality sweeps · validator/epoch/consensus maintenance     │
│  transfer repair · REST API · Prometheus metrics · alerts    │
└───────────────────────────┬──────────────────────────────────┘
                            │ SQL
┌───────────────────────────▼──────────────────────────────────┐
│ PostgreSQL 18.6 · baseline and forward migrations            │
└───────────────────────────┬──────────────────────────────────┘
                            │ tracked tables and functions
┌───────────────────────────▼──────────────────────────────────┐
│ Optional Hasura GraphQL for Explorer                         │
└──────────────────────────────────────────────────────────────┘
```

The service identifies each block by hash, stores every ordered DAG parent
edge and allows multiple siblings per height. The durable cursor advances
only after a complete height. At the finalized tip the writer must account
for the [exact finalized hash](docs/configuration.md#streaming-rules), even
after a restart.

Pending, inclusion, execution and finality are separate states. The writer
uses validated, phase-marked execution reports to confirm native transfers.
With [queued replay](docs/configuration.md#durable-transfer-replay), block
and transfer coverage can advance at different rates.

## Quick start

Use Docker with Compose and an observer that serves the
[`uint256` gRPC schema](protos/README.md). Both gRPC and HTTP must be reachable
from the Indexer container. For an observer running on the Docker host, use
`NODE_HOST=host.docker.internal` and make sure it listens on a reachable
interface. Inside the container, `127.0.0.1` refers to the container itself.

These commands start a fresh database. If you already have data, follow
the [upgrade procedure](migrations/README.md#existing-database) first.

```sh
cp .env.example .env
# In .env, match NODE_HOST, the ports and NATIVE_TOKEN_DECIMALS to the observer.
docker compose up -d --build
docker compose logs migrate

curl http://localhost:9090/health
curl http://localhost:9090/ready
curl http://localhost:9090/status
```

The one-shot `migrate` service applies the embedded baseline and all pending
revisions before the Indexer starts. Once `/ready` returns HTTP 200,
inspect the logs, metrics and indexed blocks.

```sh
docker compose logs -f indexer
docker compose logs metrics-cron          # initial rollup and three-minute refresh
curl http://localhost:9090/metrics
curl 'http://localhost:9090/api/blocks?page=1&limit=5'
```

### Optional GraphQL API for Explorer

The [Hasura overlay](docker-compose.hasura.yml) runs Hasura v2.51.4 against
the same database as the Rust migrator. It waits for migrations to complete.
The default stack still runs without Hasura.

The overlay gives each Hasura SQL statement 30 seconds. PostgreSQL enforces
the deadline independently of the HTTP client. See [Hasura timeouts](docs/configuration.md#hasura-timeouts)
for overrides and existing deployments.

`get_block_ancestors` and `get_block_descendants` return one row per reachable
block hash with the shortest distance in edges. A traversal that exceeds its
[work limits](migrations/README.md#block-traversal) fails even if the caller
requests a single row. Check GraphQL `errors` before using the result.

Use Bash 4+, curl and jq. Export a unique `HASURA_ADMIN_SECRET` in your shell
before running both commands. The [initialization script](scripts/full-init-hasura.sh)
reads the process environment. Keep the secret out of the Explorer configuration.

```sh
docker compose -f docker-compose.yml -f docker-compose.hasura.yml up -d --build hasura
bash scripts/full-init-hasura.sh
```

This starts PostgreSQL, the migration job and Hasura. Start the indexer as
described above to populate the database. Explorer can now query
`http://127.0.0.1:8080/v1/graphql` and subscribe at
`ws://127.0.0.1:8080/v1/graphql`. The published port is local to the host.

For an existing Hasura instance, set `HASURA_BASE` to its base URL and run
only the script. It expects a migrated `default` source,
`HASURA_GRAPHQL_UNAUTHORIZED_ROLE=public` and
`HASURA_GRAPHQL_STRINGIFY_NUMERIC_TYPES=true`. Review the tracked objects
before applying metadata. The script replaces their public select permissions,
allows all columns on those objects with a 5,000-row limit, enables aggregates
on six relations and verifies unauthenticated queries. Rerun it after schema
changes to refresh metadata.

## Build from source

The pinned toolchain is Rust 1.97.0. The [build script](crates/indexer/build.rs)
uses `protoc` to compile the [`uint256` schema](protos/README.md) into one
embedded descriptor set. Rebuild the binary after changing a definition.

```sh
rustup show                     # rust-toolchain.toml selects 1.97.0
protoc --version
cargo build --release --locked
cargo test --release --locked
```

The examples below assume `target/release` is on your `PATH`.

```sh
asi-chain-indexer --help
asi-chain-indexer                                  # serve
asi-chain-indexer --start-from 100                 # fresh database, first height
asi-chain-indexer migrate status                   # schema version and pending work
asi-chain-indexer migrate upgrade                  # apply pending migrations
asi-chain-indexer migrate baseline                 # adopt the baseline schema
asi-chain-indexer reindex-transfers                # repair native transfer history
asi-chain-indexer requeue-transfer BLOCK_HASH      # retry a stopped transfer job
asi-chain-indexer backfill-transfer-intents        # fill unverified source-derived transfers locally
asi-chain-indexer backfill-finality --from-height 0 --to-height 1000 --dry-run
asi-chain-indexer --healthcheck                    # container health probe
```

The storage tests that need PostgreSQL create and drop disposable databases.
Run them with a local role that has `CREATEDB`.

```sh
INDEXER_STORAGE_TEST_ADMIN_URL=postgres://postgres@127.0.0.1:5432/postgres \
  cargo test --release --locked -- --ignored
```

Build the image from the repository root.

```sh
docker build -f crates/indexer/Dockerfile -t asi-chain-indexer-rust:local .
```

## Configuration

The binary validates its environment at startup. These are its defaults.
Compose sets some values separately, including `NODE_HOST` and `DATABASE_URL`.
See the [configuration reference](docs/configuration.md) for details.

| Variable | Default | Purpose |
| --- | --- | --- |
| `DATABASE_URL` | local `asichain` database | PostgreSQL connection string |
| `NODE_HOST` / `GRPC_PORT` / `HTTP_PORT` | `localhost` / `40452` / `40453` | Observer endpoints |
| `NODE_PROTOCOL_PROFILE` | `uint256` | Leave unset or set to `uint256`. The writer rejects other values |
| `NATIVE_TOKEN_DECIMALS` | `18` | Match the observer's token precision. Both 8 and 18 decimals use the same schema |
| `START_FROM_BLOCK` | `0` | First height on a fresh database |
| `ENABLE_ASI_TRANSFER_EXTRACTION` | `true` | Confirm transfers from replay reports. Set to `false` to store [unverified requests](#unverified-transfers) from deployment terms |
| `TRANSFER_REPLAY_WORKERS` | `0` | Keep synchronous extraction or use 1–8 workers for [durable replay](docs/configuration.md#durable-transfer-replay) |
| `MONITORING_PORT` | `9090` | Read API and metrics listener |

Migration commands also read `MIGRATION_STATEMENT_TIMEOUT_SECONDS` (default
`300`, range 1–86400) and require an explicit `DATABASE_URL`.

## HTTP API

| Endpoint | Description |
| --- | --- |
| `GET /health` | Process liveness |
| `GET /ready`, `GET /readiness` | Database and observer readiness (`503` when unavailable) |
| `GET /status` | Cursor, tip, lag, coverage, finality, replay timings and configuration |
| `GET /metrics` | Prometheus exposition |
| `GET /api/stats/network` | Network summary, deployment mix and trailing rates |
| `GET /api/blocks` | Paginated blocks |
| `GET /api/blocks/search?q=` | Block hash prefix search |
| `GET /api/blocks/{height}` | Block by height |
| `GET /api/deployments` | Paginated deployments, filterable by deployer and error flag |
| `GET /api/deployments/search?q=` | Search by deployment ID or deployer |
| `GET /api/deployments/{id}` | Deployment by identifier |
| `GET /api/pending-deploys/{sig}/height` | Optional [pending height diagnostics](docs/configuration.md#pending-height-diagnostics) for one signature |
| `GET /api/transfers` | Transfers matching optional `from` and `to` addresses, including unverified requests |
| `GET /api/validators` | Current validator set |
| `GET /api/address/{address}` | Balance for a vault address |
| `GET /api/address/{address}/transfers` | Transfer history for a vault address |

Pages start at `page=1` with `limit=20` by default. The maximum limit is 100.
Amounts are strings, as are row integers outside JavaScript's safe range.
`GET /api/transfers` orders rows by deployment timestamp and then
transfer ID, both descending. The total and rows share a database snapshot.
Large offsets can still [use temporary files](docs/performance.md#transfer-pages).

### Block deployment counts

In the block list, search results, block detail and Hasura `blocks` queries,
`deployment_count` counts the rows in `deployments` currently assigned to that
exact `block_hash`. Each `deploy_id` has one row. When the writer assigns that
row to another block, the old count decreases and the new count increases,
even between siblings at the same height. Assigning the same hash again
leaves the count unchanged. Historical inclusions are outside this count.

`GET /api/deployments/{id}` returns the current assignment.
`GET /api/blocks/{height}` selects the first hash in ascending order at that
height and returns the matching `deployments` array. Use the full hash when
comparing siblings. Separate requests can observe different commits.
See the [upgrade and consistency check](migrations/README.md#block-deployment-counts)
for existing databases.

### Unverified transfers

When `ENABLE_ASI_TRANSFER_EXTRACTION=false`, the writer does not fetch or decode
replay reports for indexing. It still parses standard single-transfer terms from
the Rust client and Wallet SDK (up to 8 KiB). It stores matching requests
in `transfers` with `status='unverified'` and exact amounts at the block's
recorded precision. The sender must match the deployer. The writer skips
errored deploys and malformed or unsupported terms without extra node requests.

Clients of `/api/transfers` and Hasura `transfers` queries, including Explorer,
should label these rows as unverified. They do not establish that funds moved.
`reindex-transfers` replaces an unverified row with `status='success'` when
it confirms the corresponding movement from a replay report.
`network_metrics_buckets.transfers_count` counts unverified rows as well.

For history already indexed while fallback storage was unavailable, run
`asi-chain-indexer backfill-transfer-intents` once with the writer stopped. It
reads stored deployment terms and blocks only, makes no node requests, is
idempotent, and reconciles already materialized metrics buckets that overlap the
backfilled timestamps.

## Operations

**One writer per database.** The writer holds a PostgreSQL session advisory lock.
Drain the replay queue and stop the writer before running `reindex-transfers`
or `backfill-transfer-intents`. Both commands take the same lock.
`backfill-finality` and `requeue-transfer` run without it.

**Restart and history.** A restart resumes the durable cursor. A later start
height is accepted only when the observer confirms it and history is intentionally
partial. Otherwise the writer reports both heights and stops. The coverage ledger
records pruned bodies. In synchronous mode, HTTP 410 for a required replay stops
the writer so an operator can select an observer that still serves the history.

**Optional transfer queue.** With workers enabled, each non-genesis block commits
with its deployments, parent edges and replay job. Transfers can appear later.
HTTP 410 stops the affected job and delays its descendants while independent
branches continue. Check `transfer_replay.complete_through` and
`transfer_replay.partial` in `GET /status` for coverage gaps even after the
queue drains. See the [recovery procedure](docs/configuration.md#durable-transfer-replay)
and [mixed load measurements](docs/performance.md#durable-transfer-replay).

**Replay limits.** The synchronous writer and transfer repair validate each replay before
acquiring the block transaction's connection. The default HTTP body limit is
64 MiB per report. Queued workers also respect their share of the response
budget. See [replay limits and timings](docs/configuration.md#replay-limits-and-timings)
for sizing and diagnostics.

**Idle cost.** Maintenance reuses the finalized header from the sync cycle. A
caught-up writer asks the observer for one header per cycle and reads the validator
feed only when maintenance runs, by default every 60 seconds.

**Finality and repair.** `backfill-finality` promotes stored heights in bounded
batches and supports `--dry-run`. `reindex-transfers` rebuilds native transfer
history atomically per block, preserves recorded precision and canonical deploy
owners, and clears the upstream repair marker only after the whole pass succeeds.
`backfill-transfer-intents` fills unverified source-derived transfers from stored
terms without contacting an observer.

**Schema.** The service validates the tables, views, column types, numeric
capacity, rollup key and peak-TPS functions it uses. An incompatible database names
the affected objects. Migrations are embedded in the binary and tracked in
`public._sqlx_migrations`.

```sh
asi-chain-indexer migrate status     # current, pending, modified or dirty
asi-chain-indexer migrate upgrade    # apply pending revisions
asi-chain-indexer migrate baseline   # record the baseline on an existing schema
```

`upgrade` refuses a non-empty untracked database. `baseline` accepts only an
untracked database matching the full baseline catalog. Run `upgrade` after
adoption to apply forward revisions. For v0.3.1, expect `current: 20270101210036`
and `pending: none`. See [migrations](migrations/README.md).

## Metrics

The `metrics-cron` service refreshes the statistics rollups at startup and every
three minutes. It also saves the [four transaction tab totals](migrations/README.md#transaction-tab-totals)
in one `indexer_state` row for Explorer. Existing installations need the updated
`scripts/refresh-network-metrics-once.sh` in the cron container.

`network_metrics_buckets` covers thirty days by default. When the table is
empty, Explorer falls back to a slower aggregation of raw data. See
[migrations](migrations/README.md#network-metrics-rollup) for the refresh model
and timeouts. To recompute existing buckets, run
`scripts/rebuild-network-metrics-buckets.sh` for a dry run and pass
`--apply` to commit the changes.

| Metric | Measurement |
| --- | --- |
| `indexer_chain_deployments_per_second` | Stored deploy inclusions in the minute ending at the latest indexed non-genesis block timestamp |
| `indexer_indexing_deployments_per_second` | Newly committed deploys in the last minute of wall time |
| `indexer_http_request_duration_seconds` | Server latency histogram by endpoint, method and HTTP status |
| `indexer_sync_lag_blocks` | Heights between the block cursor and the observed finalized tip |
| `indexer_transfer_replay_lag_blocks` | Cursor heights from the earliest unfinished replay job |
| `indexer_trace_bytes` | Histogram of replay body sizes, including rejected sizes |
| `indexer_trace_oversized_total` / `indexer_trace_decode_failures_total` | Size limit rejections and invalid replay reports |
| `indexer_block_stage_duration_seconds` | Per-stage latency including replay fetch, decode, pool wait and block transaction |
| `process_cpu_seconds_total` | CPU seconds used by the Linux service process |
| `process_resident_memory_bytes` | Current resident memory of the Linux service process |

Chain TPS uses block timestamps. Catch-up throughput uses wall time.
One deployment can carry multiple transfers, and transfer counts can include
`unverified` requests.

Estimate the server-side p95 in milliseconds for successful GET requests over
five minutes with PromQL. The histogram groups requests by route, including
all page sizes and filters. The [replay benchmark](#replay-benchmark) times
one specific request from the client through receipt of the full response.

```promql
1000 * histogram_quantile(0.95,
  sum by (le, endpoint) (
    rate(indexer_http_request_duration_seconds_bucket{method="GET",status="200"}[5m])
  )
)
```

## Compatibility

| Component | Supported |
| --- | --- |
| Rust | 1.97.0 |
| PostgreSQL | 18.6, schema baseline `20261212000000` plus forward migrations |
| gRPC schema | [`uint256`](protos/README.md) for the observer and pending deploy validators |
| Hasura | v2.51.4, with `HASURA_GRAPHQL_STRINGIFY_NUMERIC_TYPES=true` |
| Node API | Read-only gRPC and HTTP |

If you previously selected `classic`, follow the
[upgrade steps](docs/configuration.md#upgrading-to-uint256) before replacing the
writer. The protocol change requires no PostgreSQL migration.

After a negative finality result or a failed block read, the indexer can check
for a readable body with `GET /api/block/{hash}/availability`. A successful
probe returns JSON `true` regardless of finality. Only HTTP 404 with
`endpoint_not_found` triggers a single legacy `GET /api/block/{hash}` within
the same timeout. A `block_not_found` response means the block is unknown.
The indexer checks support on each call, so observer upgrades and rollbacks
need no indexer restart.

Raw amounts are bounded by `uint256` and stored as
`NUMERIC`, with per-row token precision preserved. The service never signs,
funds, transfers or mutates node state.

## Repository layout

```text
crates/indexer/        Rust service, Dockerfile and service guide
protos/uint256/        Vendored node protocol definitions
migrations/            Baseline and forward-only revisions, embedded by the runner
scripts/               Network metrics, peak-TPS refresh and Hasura metadata
docs/                  Configuration and performance references
docker-compose.yml     PostgreSQL, indexer and metrics cron
docker-compose.hasura.yml  Optional GraphQL service
```

## Development

Branch from `origin/dev` and target `dev` for ordinary pull requests. CI runs on
pushes and pull requests to both `dev` and `main`. See [Contributing](CONTRIBUTING.md).

```sh
cargo fmt -- --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked --release
cargo test --locked --release -- --ignored     # needs INDEXER_STORAGE_TEST_ADMIN_URL
```

CI runs the same checks on Rust 1.97.0 with a PostgreSQL service, builds the
release image, and audits the committed lockfile with RustSec.

## Releases

Versions follow the workspace package version. See [CHANGELOG.md](CHANGELOG.md)
and the [releases](https://github.com/asi-alliance/asi-chain-indexer/releases)
page.

## License

Apache License 2.0 — see [LICENSE](LICENSE).
