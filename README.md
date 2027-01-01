# ASI Chain Indexer — Rust

[![CI (dev)](https://github.com/asi-alliance/asi-chain-indexer/actions/workflows/ci.yml/badge.svg?branch=dev)](https://github.com/asi-alliance/asi-chain-indexer/actions/workflows/ci.yml)
[![CI (main)](https://github.com/asi-alliance/asi-chain-indexer/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/asi-alliance/asi-chain-indexer/actions/workflows/ci.yml)
[![Rust 1.97.0](https://img.shields.io/badge/rust-1.97.0-orange)](rust-toolchain.toml)
[![PostgreSQL 18.6](https://img.shields.io/badge/postgresql-18.6-blue)](docker-compose.yml)
[![License: Apache 2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)

A standalone Indexer for ASI Chain observers. One binary reads blocks, deploys
and execution reports over gRPC and HTTP, commits them to the ASI Chain Indexer
PostgreSQL schema in order, and serves the read API and Prometheus metrics.

## Why this service

On a deterministic backlog of **1,000 deployments carrying 50,000 successful
transfers**, the Rust writer reached the committed cursor in **28.7 s** while the
Python reference took **217.1 s** — **7.6× faster**, with **87% less peak memory**
and **97% less process CPU time**.

| Workload and service | Catch-up | Deploys/s | Transfers/s | Peak PSS |
| --- | ---: | ---: | ---: | ---: |
| 1,000 × 50 — Python | 217.09 s | 4.6 | 230 | 381.9 MiB |
| 1,000 × 50 — Rust | **28.69 s** | **34.9** | **1,743** | **49.8 MiB** |

Both services produced the same ledger rows and final cursor. Medians of three
paired runs on identical fixtures; see [performance](docs/performance.md) for the
method, all samples and caveats.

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
│  finality sweeps · validator/epoch/consensus maintenance      │
│  transfer repair · REST API · Prometheus metrics · alerts     │
└───────────────────────────┬──────────────────────────────────┘
                            │ SQL
┌───────────────────────────▼──────────────────────────────────┐
│ PostgreSQL 18.6 - Indexer schema baseline                    │
└───────────────────────────┬──────────────────────────────────┘
                            │ tracked tables and functions
┌───────────────────────────▼──────────────────────────────────┐
│ Optional Hasura GraphQL for Explorer                         │
└──────────────────────────────────────────────────────────────┘
```

The service keeps pending, inclusion, execution and finality separate, stores
every ordered DAG parent edge and allows multiple siblings per height. The
durable cursor advances only after a complete height. Successful native
movements come from validated, phase-marked execution reports, never from source
text.

## Quick start

Requirements: Docker with Compose, network access to an observer's gRPC and HTTP
ports.

```sh
cp .env.example .env
# Set NODE_HOST, the ports and NATIVE_TOKEN_DECIMALS for your observer.
docker compose up -d

curl http://localhost:9090/health
curl http://localhost:9090/status
```

Compose applies the embedded schema baseline through the one-shot `migrate`
service, then starts the Indexer once the migration succeeds. Check it with
`docker compose logs migrate`; see [migrations](migrations/README.md) for the
migration model.

Useful follow-ups:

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

The pinned toolchain is Rust 1.97.0. Building needs `protoc` because all four wire
profiles are compiled into the binary.

```sh
rustup show                     # rust-toolchain.toml selects 1.97.0
protoc --version
cargo build --release --locked
cargo test --release --locked
```

The binary is `target/release/asi-chain-indexer`:

```sh
asi-chain-indexer --help
asi-chain-indexer                                  # serve
asi-chain-indexer --start-from 100                 # fresh database, first height
asi-chain-indexer migrate status                   # schema version and pending work
asi-chain-indexer migrate upgrade                  # apply pending migrations
asi-chain-indexer migrate baseline                 # adopt the baseline schema
asi-chain-indexer backfill-ca-canary               # repair Protocol 7 genesis and unknown costs
asi-chain-indexer reindex-transfers                # repair native transfer history
asi-chain-indexer requeue-transfer BLOCK_HASH      # retry a stopped transfer job
asi-chain-indexer backfill-transfer-intents        # fill unverified source-derived transfers locally
asi-chain-indexer backfill-finality --from-height 0 --to-height 1000 --dry-run
asi-chain-indexer --healthcheck                    # container health probe
```

The storage tests that need PostgreSQL are marked ignored. Point them at a local
role with `CREATEDB`:

```sh
INDEXER_STORAGE_TEST_ADMIN_URL=postgres://postgres@127.0.0.1:5432/postgres \
  cargo test --release --locked -- --ignored
```

The image is built from the repository root:

```sh
docker build -f crates/indexer/Dockerfile -t asi-chain-indexer-rust:local .
```

## Configuration

Settings are environment variables validated at startup. The
[configuration reference](docs/configuration.md) lists every variable, default
and constraint. The settings operators change first:

| Variable | Default | Purpose |
| --- | --- | --- |
| `DATABASE_URL` | local `asichain` database | PostgreSQL connection string |
| `NODE_HOST` / `GRPC_PORT` / `HTTP_PORT` | `localhost` / `40452` / `40453` | Observer endpoints |
| `NODE_PROTOCOL_PROFILE` | `uint256` | [Observer wire profile](protos/README.md) (`uint256`, `classic`, `ca-canary` or `cost-accounted-rho`) |
| `NATIVE_TOKEN_DECIMALS` | `18` | Checked against the observer at startup |
| `START_FROM_BLOCK` | `0` | First height on a fresh database |
| `ENABLE_ASI_TRANSFER_EXTRACTION` | `true` | Derive confirmed native transfers from replay reports; when `false`, store source-derived `unverified` transfers instead |
| `TRANSFER_REPLAY_WORKERS` | `0` | Keep synchronous extraction or use 1–8 workers for [durable replay](docs/configuration.md#durable-transfer-replay) |
| `MONITORING_PORT` | `9090` | Read API and metrics listener |

For Protocol 7 cost accounting, use `NODE_PROTOCOL_PROFILE=ca-canary`.
The earlier `cost-accounted-rho` profile targets funded offers with a separate
deploy ID. Both use the standard [migrations](migrations/README.md).
The canary observer can return HTTP 501 for required non-genesis reports.
Set `ENABLE_ASI_TRANSFER_EXTRACTION=false` and `TRANSFER_REPLAY_WORKERS=0`
for block, deploy, validator and genesis indexing on such an observer.
Keep extraction off until the reporting source supplies settled outcomes.
A current block cursor and successful wallet replies alone cannot confirm
wallet history. Unknown ordering costs are stored as SQL `NULL` in
`deployments.phlo_cost`.
See [Protocol 7 setup and upgrades](docs/configuration.md#protocol-7-setup-and-upgrades)
and [wire details](protos/README.md#ca-canary).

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
| `GET /api/blocks/search?q=` | Block search |
| `GET /api/blocks/{height}` | Block by height |
| `GET /api/deployments` | Paginated deployments, filterable by deployer and error flag |
| `GET /api/deployments/search?q=` | Deployment search |
| `GET /api/deployments/{id}` | Deployment by identifier |
| `GET /api/pending-deploys/{sig}/height` | Optional [pending height diagnostics](docs/configuration.md#pending-height-diagnostics) for one signature |
| `GET /api/transfers` | Paginated transfers, including unverified source-derived requests |
| `GET /api/validators` | Current validator set |
| `GET /api/address/{address}` | Balance for a vault address |
| `GET /api/address/{address}/transfers` | Transfer history for a vault address |

Pages use `page` (from 1) and `limit` (maximum 100). Amounts and integers above
JavaScript's safe range are serialized as strings.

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
the Rust client and Wallet SDK (Rust profile, up to 8 KiB) using the block's
recorded precision (18 decimals on Rust nodes) and stores matching requests in
the existing `transfers` table with `status='unverified'` and exact amounts. The
sender must match the deployer; errored deploys and malformed or unsupported
terms are skipped. This needs no extra node requests. The fallback covers
legacy ASIVault templates only. [Protocol 7 wallet calls](protos/README.md#ca-canary)
require replay reports and produce no unverified rows.

Unverified rows are immediately available through the existing `/api/transfers`
endpoint and Hasura `transfers` queries (including Explorer), which should show
them as unverified rather than as confirmed movements. Balances and confirmed
history remain based on finalized ledger state. When replay extraction is
enabled, confirmed transfers keep `status='success'`; `reindex-transfers`
replaces an unverified row when it confirms the corresponding movement.
`network_metrics_buckets.transfers_count` counts unverified rows as well.

For history already indexed while fallback storage was unavailable, run
`asi-chain-indexer backfill-transfer-intents` once with the writer stopped. It
reads stored deployment terms and blocks only, makes no node requests, is
idempotent, and reconciles already materialized metrics buckets that overlap the
backfilled timestamps.

## Operations

**One writer per database.** The writer holds a PostgreSQL session advisory lock.
Stop the Python writer before starting this service on the same database, and the
reverse. `backfill-finality` intentionally runs without the writer lock.

**Restart and history.** A restart resumes the durable cursor. A later start
height is accepted only when the observer confirms it and history is intentionally
partial; otherwise the writer reports both heights and stops. Pruned bodies are
recorded in the coverage ledger. By default HTTP 410 for a required replay stops
the writer so an operator can select an observer that still serves the history.

**Optional transfer queue.** With workers enabled, each non-genesis block commits
with its deployments, parent edges and replay job. Transfers can appear later.
An unavailable replay delays its descendants while independent branches continue.
Read `transfer_replay` in `GET /status` for the earliest unfinished height, stopped jobs
and known history gaps. See the [recovery procedure](docs/configuration.md#durable-transfer-replay)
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
terms without contacting an observer. Stop the writer first for both commands.

**Schema.** The service validates the tables, views, column types, numeric
capacity, rollup key and peak-TPS functions it uses. An incompatible database names
the affected objects. Migrations are embedded in the binary and tracked in
`public._sqlx_migrations`:

```sh
asi-chain-indexer migrate status     # current, pending, modified or dirty
asi-chain-indexer migrate upgrade    # apply pending revisions
asi-chain-indexer migrate baseline   # record the baseline on an existing schema
```

`upgrade` refuses a non-empty untracked database. `baseline` verifies the full
catalog before recording anything, so an existing 000–009 database can switch to
the Rust runner without replaying SQL. See [migrations](migrations/README.md).

## Metrics

The `metrics-cron` service refreshes the statistics rollups at startup and every
three minutes. It also saves the [four transaction tab totals](migrations/README.md#transaction-tab-totals)
in one `indexer_state` row for Explorer. Existing installations need the updated
`scripts/refresh-network-metrics-once.sh` in the cron container.

`network_metrics_buckets` covers thirty days by default and is
the fast path for the Explorer's statistics query; an empty table falls back to
a slower raw aggregation. See [migrations](migrations/README.md#network-metrics-rollup)
for the refresh model and timeouts. After upgrading to the metrics refresh fix,
existing buckets can be recomputed safely with
`scripts/rebuild-network-metrics-buckets.sh` (dry run by default; pass
`--apply` to commit).

| Metric | Measurement |
| --- | --- |
| `indexer_chain_deployments_per_second` | Stored deploy inclusions in the minute ending at the latest indexed non-genesis block timestamp |
| `indexer_indexing_deployments_per_second` | Newly committed deploys in the last minute of wall time |
| `indexer_trace_bytes` | Histogram of replay body sizes, including rejected sizes |
| `indexer_trace_oversized_total` / `indexer_trace_decode_failures_total` | Size limit rejections and invalid replay reports |
| `indexer_block_stage_duration_seconds` | Per-stage latency including replay fetch, decode, pool wait and block transaction |
| `process_cpu_seconds_total` | CPU seconds used by the Linux service process |
| `process_resident_memory_bytes` | Current resident memory of the Linux service process |

Catch-up throughput and chain TPS are different measurements: deployments are
counted by their containing block timestamps, while transfer rows include
confirmed movements and source-derived `unverified` requests when extraction is
disabled.

## Compatibility

| Component | Supported |
| --- | --- |
| Rust | 1.97.0 |
| PostgreSQL | 18.6, schema baseline `20261212000000` plus forward migrations |
| Wire profiles | `uint256`, `classic`, `ca-canary` and `cost-accounted-rho`, selected at runtime |
| Hasura | v2.51.4, with `HASURA_GRAPHQL_STRINGIFY_NUMERIC_TYPES=true` |
| Node API | Read-only gRPC and HTTP |

After a negative finality result or a failed block read, the indexer can check
for a readable body with `GET /api/block/{hash}/availability`. A successful
probe returns JSON `true` regardless of finality. Only HTTP 404 with
`endpoint_not_found` triggers a single legacy `GET /api/block/{hash}` within
the same timeout. A `block_not_found` response means the block is unknown.
The indexer checks support on each call, so observer upgrades and rollbacks
need no indexer restart.

Monetary values stay exact: raw amounts are `uint256`-bounded and stored as
`NUMERIC`, with per-row token precision preserved. The service never signs,
funds, transfers or mutates node state.

## Repository layout

```text
crates/indexer/        Rust service, Dockerfile and service guide
protos/                Vendored node protocol definitions and source revisions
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
