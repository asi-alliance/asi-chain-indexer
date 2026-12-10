# Standalone ASI Chain Indexer

The `asi-chain-indexer` binary reads the observer over gRPC and HTTP, reconciles execution reports and commits blocks, deploys, native transfer lifecycles, successful movements and genesis allocations to the existing PostgreSQL schema. It serves the Indexer REST endpoints and Prometheus metrics. PostgreSQL, Hasura and the network metrics refresh job continue to run as separate services.

## Local build and startup

Build from the repository root with Rust 1.97.0 and protoc. Both vendored wire profiles are compiled into the binary. Choose `uint256` or `classic` with `NODE_PROTOCOL_PROFILE`; startup checks the configured native precision against the observer.

```sh
cargo build --release --locked --manifest-path rust/indexer/Cargo.toml
cargo test --release --locked --manifest-path rust/indexer/Cargo.toml
rust/indexer/target/release/asi-chain-indexer --help
```

With a prepared Indexer database and a local observer, set `DATABASE_URL`, `NODE_HOST`, `GRPC_PORT`, `HTTP_PORT` and `NATIVE_TOKEN_DECIMALS`, then run the binary. The default monitoring port is 9090. The Docker runtime contains the compiled application and runs as an unprivileged user.

```sh
docker compose -f docker-compose.yml -f docker-compose.rust.yml build indexer
docker compose -f docker-compose.yml -f docker-compose.rust.yml up -d postgres indexer
```

Select the observer and database in your Compose environment before starting. Operate a single writer per database, including when switching between the Python and Rust services. Rust writers also take a PostgreSQL session advisory lock. New Compose database volumes use the shipped SQL revisions. Existing databases follow the project's [migration and adoption procedure](../../migrations/README.md). Historical transfer repair and schema migration are separate operations.

## Sync, recovery and metrics

On a fresh database, `START_FROM_BLOCK` selects the first height to index. A start above the finalized tip waits for the chain to advance. If the observer confirms metadata at a later height but omits the requested height, the writer reports both heights and stops before advancing the cursor. An archive observer can supply the missing history. Selecting the reported later height explicitly accepts partial history. After indexing starts, a restart resumes the saved cursor. The `config` object in `/status` exposes the configured `start_from_block` and the accepted `initial_history_height`.

At startup the writer checks the PostgreSQL objects it uses, including the peak TPS table, view and functions from migration 009. An incompatible database produces an error naming the affected objects. Run `python -m src.migrate status` in the Python image and follow the [migration guide](../../migrations/README.md) for the reported database state.

The writer consumes the range through the last finalized height, keeps all served DAG siblings and advances the durable cursor after a complete height. A retryable sibling or an invalid replay holds the cursor. An explicitly pruned body enters the coverage ledger. A missing ancestor starts a bounded, checkpointed walk. HTTP 410 on a required replay terminates the writer so the operator can select an observer with the necessary history.

Validator, epoch and consensus records are refreshed when the cursor advances, and then every `MAINTENANCE_INTERVAL` seconds (default 60) while the chain is idle. Maintenance reuses the finalized block that the sync cycle already fetched, so a caught-up writer asks the observer for one header per cycle; the validator feed is read only when maintenance runs.

`/health` checks the process. `/ready` and `/readiness` probe PostgreSQL and the observer. `/status` includes the database cursor, observed tip, coverage and finality. `/api/stats/network` and `/metrics` expose the deployment rates over a 60-second window.

| Metric | Measurement |
| --- | --- |
| `indexer_chain_deployments_per_second` | Stored deploy inclusions in the minute ending at the latest indexed non-genesis block timestamp, divided by 60 |
| `indexer_indexing_deployments_per_second` | Newly committed deploys in the last minute of wall time, divided by 60 |
| `process_cpu_seconds_total` | CPU seconds used by the Linux service process |
| `process_resident_memory_bytes` | Current resident memory of the Linux service process |

Use the benchmark's catch-up rates for a fixed backlog. Successful transfers and deployments are separate counts. A deployment can contain multiple transfers.

For historical peak TPS, apply migration 009 and run the network metrics refresh job. It groups inclusions by the deployment's own timestamp. Hasura exposes `get_peak_tps(p_range_hours, p_window_seconds)` to the public role. The range ends at the newest aggregated deployment second. A one-second window returns the busiest second. A 60-second window returns the highest deployment count in any sliding minute divided by 60. See the [GraphQL guide](../../GRAPHQL_GUIDE.md) for a query.

```sh
asi-chain-indexer --start-from 100
asi-chain-indexer backfill-finality --from-height 0 --to-height 1000 --dry-run
asi-chain-indexer backfill-finality --from-height 0 --to-height 1000
asi-chain-indexer reindex-transfers
```

Stop the writer before transfer repair. Each repaired block commits atomically and preserves its recorded precision and the canonical owner of a duplicated deploy. The required-backfill flag clears after the entire pass succeeds. The existing Alembic operator commands and Hasura metadata scripts remain available from the repository's Python image.

## Reproducing the service comparison

The [benchmark report](../../docs/benchmarks/standalone-rust.md) gives wall time, committed deployments and transfers per second, process memory, and CPU for both services on 5,000 and 50,000 transfers.

Use the Linux Docker CLI or WSL with Docker integration. The harness creates a new internal-only Compose network, an observer serving deterministic protobufs and replay bodies, and two fresh PostgreSQL databases. Each timed service starts with its genesis committed. The other implementation is stopped during its counterpart's sample. The harness checks the final cursor, expected counts and stable columns of 15 tables and views, excluding local insertion timestamps and surrogate identifiers. It tears down its own project and volumes after comparison.

Use a Python reference image built at the desired baseline, a Python test image built from that same profile that includes the generated stubs and test helpers, and the standalone image built above. To build local Python images from a clean reference checkout, use the repository Dockerfile's `production` and `test` targets.

```sh
export INDEXER_PYTHON_IMAGE=asi-indexer-python:reference
export INDEXER_FIXTURE_IMAGE=asi-indexer-fixture:local
export INDEXER_RUST_IMAGE=asi-chain-indexer-rust:local
python3 tests/rust_runtime/benchmark.py --blocks 20 --deploys 500 --payments 10 --verify-maintenance
python3 tests/rust_runtime/benchmark.py --blocks 20 --deploys 1000 --payments 50 --rust-first --verify-peaks
```

The sampler runs in a separate container and reads the Indexer process tree's CPU time and proportional set size (PSS) from Linux procfs. PSS apportions shared pages among processes. Memory is sampled at 200 ms intervals. PostgreSQL CPU comes from its own container's cgroup. Wall time starts when the observer releases the backlog and ends when the final cursor is visible in PostgreSQL. The fixture, sampler, database and Hasura are outside the Indexer memory measurement.

Run `python3 tests/rust_runtime/sync_faults.py` with the same image variables to exercise SIGKILL and restart, retryable and permanently pruned siblings, bounded ancestor recovery, pending snapshots and unavailable replay history. The `--verify-maintenance` benchmark option checks a dry-run and applied finality backfill, aborts transfer repair with an injected missing report, retries it and compares every stable projection again.

Run `python3 tests/rust_runtime/peak_tps.py` with the same images to verify the historical rollup through PostgreSQL and anonymous Hasura queries on Rust-written deployments.

Run `python3 tests/rust_runtime/auxiliary_parity.py` to compare both writers on populated validator, bond, block-validator, epoch, network statistics, pending deployment and native result alias records. The fixture changes the validator set, marks a pending deployment as rejected and joins two sibling blocks with a common deployment. The test checks expected values and compares stable row digests at two finalized heights.
