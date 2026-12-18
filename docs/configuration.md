# Configuration reference

All settings are read from the environment at process start. Values are validated
before the writer touches the database; an invalid value stops the process with a
message that names the setting.

Durations are in seconds and accept fractional values unless noted otherwise.
Booleans accept `true`, `false`, `1`, `0`, `yes`, `no`, `on` and `off`
(case-insensitive).

## Observer and protocol

| Variable | Default | Description |
| --- | --- | --- |
| `NODE_HOST` | `localhost` | Observer host name or address |
| `GRPC_PORT` | `40452` | Observer gRPC port used for blocks and deployments |
| `HTTP_PORT` | `40453` | Observer HTTP port used for validators, replay reports and status |
| `NODE_PROTOCOL_PROFILE` | `uint256` | Match the observer and pending nodes with `uint256`, `classic`, `ca-canary` or `cost-accounted-rho` |
| `NODE_TIMEOUT` | `30` | Per-request timeout |
| `GRPC_MAX_RECEIVE_MESSAGE_BYTES` | `67108864` | gRPC message limit (64 MiB) |
| `NATIVE_TOKEN_DECIMALS` | `18` | Native amount precision. Checked against the observer at startup; use `8` for a legacy chain |
| `DELAY_BEFORE_NODE` | `0.02` | Pause before each replayed height |

The binary embeds all four [wire profiles](../protos/README.md). Select one at
runtime for sync, pending deploys and transfer repair. Startup checks the native
precision separately. Use `ca-canary` for protocol 7 and allow read-only
`POST /api/explore-deploy` for validator membership. Other profiles use
`GET /api/validators`. Use `cost-accounted-rho` only with the earlier funded-offer
API. Neither CA profile requires a database migration.

## Database

| Variable | Default | Description |
| --- | --- | --- |
| `DATABASE_URL` | `postgresql://indexer:indexer_pass@localhost:5432/asichain` | PostgreSQL connection string. A `postgresql+asyncpg://` prefix is accepted and normalized |
| `DATABASE_POOL_SIZE` | `20` | Writer connection pool size |
| `DATABASE_POOL_TIMEOUT` | `10` | Connection acquisition timeout |
| `MIGRATION_STATEMENT_TIMEOUT_SECONDS` | `300` | Statement timeout for `migrate` commands only (1–86400) |

Startup requires the schema baseline plus every forward migration released with
the binary. The writer never migrates; use
[`migrate`](../README.md#operations) before starting it. See
[migrations](../migrations/README.md).

Migration commands (`migrate status|upgrade|baseline`) require an explicit
`DATABASE_URL`, use the session advisory lock `(14852,704)` and read
`MIGRATION_STATEMENT_TIMEOUT_SECONDS` (default `300`, range 1–86400).

The writer takes a PostgreSQL session advisory lock (`14852,703`). A second
writer on the same database is rejected, including one started for
`reindex-transfers` or `backfill-transfer-intents`. `backfill-finality` does not
take the writer lock.

## Network metrics rollup

These variables configure the `metrics-cron` service. They are not read by the
writer process.

| Variable | Default | Description |
| --- | --- | --- |
| `LOOKBACK_HOURS` | `720` | History covered by `network_metrics_buckets` (30 days) |
| `BUCKET_SECONDS` | `300` | Bucket width |
| `TPS_LOOKBACK_HOURS` | `720` | History covered by the per-second peak-TPS rollup |
| `TPS_REBUILD_MINUTES` | `10` | Tail rebuilt on every peak-TPS refresh |
| `STATEMENT_TIMEOUT_MS` | `120000` | Per-statement timeout for the refresh script |

The script also accepts `PGCONNECT_TIMEOUT` (default `5`) and runs once at
container start before `crond` schedules it every three minutes. The bucket
refresh recomputes the configured lookback window on every run, aligned to the
existing 300-second bucket grid, so late rows in older buckets and the live tail
are counted; existing historical buckets can be rebuilt from raw tables with
`scripts/rebuild-network-metrics-buckets.sh` (dry run by default; see
[migrations](../migrations/README.md#rebuilding-existing-buckets)).

## Sync and recovery

| Variable | Default | Description |
| --- | --- | --- |
| `START_FROM_BLOCK` | `0` | First height to index on a fresh database, or `--start-from` on the command line |
| `SYNC_INTERVAL` | `5` | Idle pause between sync cycles |
| `BATCH_SIZE` | `100` | Heights requested per cycle (the Compose file uses `50`) |
| `BLOCK_PREFETCH` | `2` | Bounded block prefetch window (maximum 16) |
| `ANCESTOR_RECOVERY_STEPS` | `64` | Maximum ancestors walked by a single recovery pass |
| `FINALITY_RECENT_HEIGHTS` | `64` | Recent window for the finality sweep |
| `MAINTENANCE_INTERVAL` | `60` | Validator, epoch and consensus refresh cadence while the cursor is idle |
| `ENABLE_ASI_TRANSFER_EXTRACTION` | `true` | Derive confirmed native transfers from replay reports. When `false`, store source-derived `unverified` transfers from standard client terms without replay requests. Startup is refused while the upstream `native_transfer_backfill_required` marker is set |
| `PENDING_DEPLOYS_NODES` | empty | Validator HTTP endpoints (`host:port`, comma-separated) whose deploy buffers form the pending view. Empty disables the poll |
| `PENDING_DEPLOYS_INTERVAL` | `1` | Pending poll interval (maximum 10 when nodes are configured) |
| `PENDING_DEPLOYS_TIMEOUT` | `0.5` | Pending poll request timeout; must not exceed the interval |
| `RETENTION_ALERT_BLOCKS` | `50` | Alert when the cursor comes this close to the observer retention floor |
| `FAULT_TOLERANCE_THRESHOLD` | `0.67` | Consensus participation threshold for network statistics |

Streaming rules:

- The writer consumes heights through the last finalized block and keeps every
  served DAG sibling.
- The durable cursor advances only after a complete height.
- A retryable sibling error or an invalid replay holds the cursor.
- An explicitly pruned body is recorded in the coverage ledger.
- A missing ancestor starts a bounded, checkpointed walk.
- HTTP 410 for a required replay stops the writer so an operator can select an
  observer that still has the history.

## HTTP API, metrics and cache

| Variable | Default | Description |
| --- | --- | --- |
| `MONITORING_PORT` | `9090` | HTTP API and metrics listener |
| `ENABLE_HEALTH_CHECK` | `true` | Serve `/health`, `/ready`, `/readiness`, `/status` and read endpoints |
| `ENABLE_METRICS` | `true` | Serve `/metrics` and `/api/stats/network` |
| `READ_CACHE_ENABLED` | `true` | Cache `/status` counts and transfer pages between blocks |
| `READ_CACHE_MAX_ENTRIES` | `256` | Read cache capacity |
| `LOG_LEVEL` | `INFO` | Log level for the crate target |
| `LOG_FORMAT` | `json` | `json` or plain text |

## Alerts

Alerts are delivered to a Mattermost incoming webhook and throttled per kind.

| Variable | Default | Description |
| --- | --- | --- |
| `ALERTS_ENABLED` | `false` | Enable alert delivery |
| `MATTERMOST_WEBHOOK_URL` | empty | Incoming webhook URL |
| `MATTERMOST_CHANNEL` | empty | Optional channel override |
| `MATTERMOST_USERNAME` | `asi-indexer` | Webhook display name |
| `ALERT_ENVIRONMENT` | `unknown` | Label included in alert text |
| `ALERT_THROTTLE_SEC` | `3600` | Minimum interval between identical alerts |
| `ALERT_TIMEOUT_SEC` | `5` | Webhook request timeout |
| `ALERT_MAX_TEXT_LEN` | `300` | Maximum alert text length (minimum 20) |
| `ALERT_STORE_TIMEOUT_SEC` | `1.0` | Timeout for the alert-state database write |
| `SYNC_STALL_THRESHOLD` | `3` | Consecutive failed sync cycles before `sync_stalled` |
| `NODE_UNREACHABLE_CYCLES` | `3` | Failed observer observations before `node_unreachable` |
| `CURSOR_STUCK_CYCLES` | `3` | Cycles without cursor movement while behind the tip |
| `LAG_ALERT_BLOCKS` | `500` | Lag considered unhealthy |
| `LAG_ALERT_CYCLES` | `60` | Lag samples retained for the trend test (minimum 2) |
| `LAG_RECOVERY_RATIO` | `0.9` | Recovery ratio required to suppress `sync_falling_behind` |

## Tests only

| Variable | Description |
| --- | --- |
| `INDEXER_STORAGE_TEST_ADMIN_URL` | Local PostgreSQL role with `CREATEDB`, used by the ignored storage tests. The host must be a loopback address or a Unix socket |
