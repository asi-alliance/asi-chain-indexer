# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Breaking changes

- Removed the `classic` gRPC profile. The Indexer now requires
  [`uint256` monetary fields](protos/README.md) from the observer and any
  validators polled for pending deploys. Before upgrading, verify those
  endpoints, then unset `NODE_PROTOCOL_PROFILE` or set it to `uint256`.
  The writer rejects other values at startup. Both 8 and 18 decimals remain
  supported through `NATIVE_TOKEN_DECIMALS`. This change requires no database
  migration. See the [upgrade steps](docs/configuration.md#upgrading-to-uint256).

### Changed

- Removed unused generator options from the [protobuf definitions](protos/README.md).
  The `uint256` message fields, services and JSON names are unchanged.
- Refreshed the [operator guide](README.md) and added [replay measurements](docs/performance.md#burst-results)
  for synchronous processing and one or four replay workers.

### Removed

- Retired the fixture generator that required a separate implementation.
  The storage test still accepts existing JSON fixtures.

## [0.3.1] - 2027-01-02

### Performance

- [#53](https://github.com/asi-alliance/asi-chain-indexer/pull/53) reduces
  PostgreSQL temporary writes for small `GET /api/transfers` pages. The query
  counts matching transfers directly and fetches full rows after pagination.
  It preserves exact totals, filters and ordering by deployment timestamp
  and transfer ID. Large offsets can still use temporary files.

Upgrading from v0.3.0 requires no migration or configuration changes.

## [0.3.0] - 2027-01-01

**Upgrade from v0.2.0.** Stop the writer and replay workers, back up
PostgreSQL and verify a restore. Run the [five forward migrations](migrations/README.md#existing-database)
with the new binary. The [count repair](migrations/README.md#block-deployment-counts)
scans the full history and blocks writes to `blocks` and `deployments`.
Allow time for the transfer call scan and the replay queue lock. Confirm
revision `20270101210036` with no pending versions before starting the new
writer. Restore the backup and previous binary together for rollback.

### Added

- [#29](https://github.com/asi-alliance/asi-chain-indexer/pull/29) records all
  four Explorer transaction tab totals in one [snapshot](migrations/README.md#transaction-tab-totals).
  The counts are exact as of `as_of_ms`. Update the script mounted in
  `metrics-cron` to refresh them at startup and every three minutes.

### Changed

- [#31](https://github.com/asi-alliance/asi-chain-indexer/pull/31) sets a
  default 30-second PostgreSQL statement timeout for Hasura in Compose.

### Fixed

- [#28](https://github.com/asi-alliance/asi-chain-indexer/pull/28) updates both
  block counts when a deploy moves between hashes, including siblings at the
  same height. The migration repairs existing mismatches. Finalization and
  updates to known blocks acquire the height lock before locking block rows
  to avoid a deadlock during reassignment.
- [#49](https://github.com/asi-alliance/asi-chain-indexer/pull/49) fixes three
  sync and replay cases found during review of [#46](https://github.com/asi-alliance/asi-chain-indexer/pull/46).
  - Hold the cursor when a range omits the finalized hash, even if it includes
    a sibling at that height. Retry the missing hash across restarts.
  - Keep a replay job pending when a parent appears after selection. The wait
    no longer consumes a retry.
  - Apply `DELAY_BEFORE_NODE` before synchronous replay when the writer reuses
    the finalized body and skips the detail request.

### Performance

- [#24](https://github.com/asi-alliance/asi-chain-indexer/pull/24) checks block
  availability without fetching the full block. If the observer lacks the
  endpoint, the Indexer falls back to the original request within the same
  timeout.
- [#41](https://github.com/asi-alliance/asi-chain-indexer/pull/41) bounds
  ancestor and descendant queries by visiting each block hash once. Run
  `asi-chain-indexer migrate upgrade` to apply the [traversal limits](migrations/README.md#block-traversal).
  Queries that exceed a limit now fail before returning any rows.
- [#45](https://github.com/asi-alliance/asi-chain-indexer/pull/45) tracks
  repeated transfer calls and reuses known ancestry across DAG merges.
- [#39](https://github.com/asi-alliance/asi-chain-indexer/pull/39) updates
  deployment counts once per affected block and statement.
  [#40](https://github.com/asi-alliance/asi-chain-indexer/pull/40) recounts
  only the transfer buckets covered by a batch of timestamps.
- [#44](https://github.com/asi-alliance/asi-chain-indexer/pull/44) indexes
  ready replay jobs and tracks outstanding parent jobs as they change.
- [#48](https://github.com/asi-alliance/asi-chain-indexer/pull/48) lets
  concurrent `/status` requests share the same count query after a cache
  invalidation. Each request still reads the current cursor and replay state.
- [#42](https://github.com/asi-alliance/asi-chain-indexer/pull/42) shortens
  waits between full pages during [catch-up](docs/configuration.md#catch-up-pacing).
  Set `SYNC_CATCH_UP_PAGES=1` for the previous pacing.
- [#43](https://github.com/asi-alliance/asi-chain-indexer/pull/43) reuses
  validated finalized deploys. [Empty summaries](docs/configuration.md#empty-block-summaries)
  require a verified observer and remain disabled by default.

## [0.2.0] - 2026-12-27

### Added

- Optional durable native transfer replay with bounded workers and retained
  response bytes, per-block recovery, separate coverage in `/status` and
  Prometheus metrics, and `requeue-transfer BLOCK_HASH` for stopped jobs.
  Run `migrate upgrade` before startup. Synchronous replay remains the default.
- Optional pending deploy height diagnostics separate the signed lower bound
  from evidence of a height deferral at each validator holding the deploy.
- Optional Hasura Compose service and `scripts/full-init-hasura.sh` for
  Explorer's public GraphQL schema on the migrated Rust database.
- When `ENABLE_ASI_TRANSFER_EXTRACTION=false`, standard Rust client and Wallet
  SDK single-transfer terms are stored in the existing `transfers` table with
  `status='unverified'`, exact amounts and block timestamps, without replay
  requests. Existing `/api/transfers` and Hasura queries expose them.
- `backfill-transfer-intents` fills `unverified` transfers for already indexed
  deployments from stored terms without contacting an observer. It is
  idempotent, requires the writer lock, and reconciles already materialized
  metrics buckets for the affected timestamps.
- `TRACE_MAX_RESPONSE_BYTES` limits replay HTTP bodies to 64 MiB by default.
  Prometheus and `/status` expose report size, decode time, pool wait and
  transaction duration.

### Fixed

- Indexing and transfer repair decode replay reports before taking the block
  write connection or advisory lock. The `write` stage now excludes decoding.
- `refresh_network_metrics_buckets()` recomputes every bucket in the configured
  lookback window on each run, aligned to the existing bucket grid. It restores
  missing buckets even before the earliest surviving row. Late rows
  whose timestamps belong to an older materialized bucket (non-monotonic
  ingestion and DAG siblings) are counted, and the trailing empty bucket at
  `v_range_end` is omitted.
- Added `scripts/rebuild-network-metrics-buckets.sh` and its SQL script for a
  transactional, advisory-locked dry-run-by-default rebuild of existing
  `network_metrics_buckets` rows from raw tables.

### Performance

- `merge_aliases` finds repeated deploys with one grouped pass over
  `native_transfer_calls` instead of seeking through every deploy ID and probing
  each one for a second event. On a 97k-block, 90.8k-call synthetic fixture the
  repeated-deploy scan falls from about 950 ms to 26 ms and the full statement
  from about 1.10 s to 0.53 s. Ancestor enumeration remains the dominant cost on
  wide fan-out fixtures.
- The grouped plan can cross PostgreSQL's JIT threshold on a batch fixture with
  one repeated deploy. `merge_aliases` now disables JIT for that statement and
  restores the transaction setting; the median full INSERT on the batch profile
  falls from 55.9 ms with JIT on to 4.6 ms, below the 15.1 ms recursive baseline.

## [0.1.0] - 2026-12-11

First standalone release of the Rust Indexer. The
[initial import](https://github.com/asi-alliance/asi-chain-indexer/commit/17884f05fbbf9f3024c07573146ec0b3ab52e2da)
records the source revision.

### Added

- Single binary that reads the observer over gRPC and HTTP, writes the ASI Chain
  Indexer PostgreSQL schema in order, and serves the read API and Prometheus
  metrics.
- `uint256` and `classic` wire profiles compiled into the binary, with startup
  validation of the configured native token precision against the observer.
- Bounded block prefetch that overlaps observer reads with PostgreSQL writes.
- Durable cursor with restart recovery, DAG sibling retention, bounded ancestor
  recovery, pruned-body coverage accounting and explicit HTTP 410 handling.
- Native transfer extraction from phase-marked execution reports, including
  historical repair through `reindex-transfers`.
- Finality sweeps and `backfill-finality` with `--dry-run` and bounded batches.
- Validator, epoch and consensus maintenance that reuses the sync cycle header and
  stops idle polling.
- Read API for blocks, deployments, transfers, validators, addresses and network
  statistics; `/health`, `/ready`, `/readiness`, `/status` and `/metrics`.
- Throttled Mattermost alerts for stalled sync, unreachable observers, cursor
  stalls, lag and retention margin.
- Compose stack with PostgreSQL 18.6, a one-shot migration service, the Indexer
  and the network metrics cron.
- Rust-native schema management: one baseline produced from the historical
  000–009 schema, embedded in the binary and applied by the sqlx migrator.
- `asi-chain-indexer migrate status|upgrade|baseline` with SHA-384 checksums,
  transaction-per-migration and `public._sqlx_migrations`.
- `migrate baseline` verifies the full public catalog and adopts an existing
  000–009 database without replaying SQL.
- CI for formatting, strict Clippy, release tests, PostgreSQL transaction and
  migration tests, release image builds and RustSec audits.

### Changed

- `/health` and `/status` report the package version instead of hardcoded values.

### Fixed

- `refresh_network_metrics_buckets()` now aggregates raw rows in one indexed pass
  instead of joining every deployment and transfer to every bucket. A 30-day
  backfill on a 518k-row fixture fell from more than 20 minutes to about one
  second; a normal three-minute tail takes about ten milliseconds.
- The rollup refresh takes a transaction-scoped advisory lock, so overlapping
  cron runs exit instead of piling up.
- `metrics-cron` runs an initial refresh before `crond`, covers 30 days by
  default, invokes the script through `sh`, and applies connect and statement
  timeouts. The script also accepts `postgresql+asyncpg://` database URLs.

### Compatibility

- PostgreSQL 18.6 with the schema baseline `20261212000000` and forward
  migrations applied by the embedded runner.
- Hasura v2.51.4 with numeric stringification enabled.

[Unreleased]: https://github.com/asi-alliance/asi-chain-indexer/compare/v0.3.1...HEAD
[0.3.1]: https://github.com/asi-alliance/asi-chain-indexer/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/asi-alliance/asi-chain-indexer/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/asi-alliance/asi-chain-indexer/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/asi-alliance/asi-chain-indexer/releases/tag/v0.1.0
