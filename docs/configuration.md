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
| `NODE_PROTOCOL_PROFILE` | `uint256` | Wire profile: `uint256` or `classic`. Must match the observer |
| `NODE_TIMEOUT` | `30` | Per-request timeout |
| `GRPC_MAX_RECEIVE_MESSAGE_BYTES` | `67108864` | gRPC message limit (64 MiB) |
| `TRACE_MAX_RESPONSE_BYTES` | `67108864` | HTTP replay body limit per report (64 MiB). Range 1–2147483647 bytes |
| `NATIVE_TOKEN_DECIMALS` | `18` | Native amount precision. Checked against the observer at startup; use `8` for a legacy chain |
| `DELAY_BEFORE_NODE` | `0.02` | Seconds to wait before fetching block details. If the writer reuses a body and needs a synchronous trace, it waits once before the trace instead. |

The binary compiles both protobuf closures into the image. The profile is a
runtime choice, but the configured native precision must agree with the observer
or startup fails.

### Replay limits and timings

The writer and `reindex-transfers` reject a `/reporting/trace` response if its
declared length exceeds `TRACE_MAX_RESPONSE_BYTES`. They also check the cumulative
bytes before appending each chunk. A body exactly at the limit is allowed.
The client reserves the validated declared length when available and caps
buffer growth requests at the limit for streamed responses. This bounds
retained response bytes. The HTTP client delivers each chunk before the size
check, so allow additional memory for that chunk, reallocations, prefetched
responses, JSON parsing and decoded events when sizing `BLOCK_PREFETCH`.
The gRPC message limit is independent.

The synchronous writer validates the replay and releases the response buffer
before waiting for the block write connection. The block lock still protects the
existing-block check and all ledger updates. Transfer repair also checks the
stored block identity and ordered parents with a short read before decoding.
It releases that connection before parsing and repeats the checks under the
write lock. In synchronous mode a missing, invalid or oversized
required replay prevents the write and keeps the sync cursor behind that
height. Check the observer response and memory budget before raising the
limit and restarting. HTTP 410 still signals permanently unavailable history.

`GET /status` exposes the configured limit in `config.trace_max_response_bytes`.
The `replay` object shows the latest sample for each stage. Fields are `null`
until sampled. Prefetch and retries can produce samples from different blocks.

| Field | Meaning |
| --- | --- |
| `trace_bytes`, `oversized` | Last complete body size or size at rejection. A rejected size is the declared length or the number of bytes seen through the first oversized chunk |
| `trace_fetch_seconds` | HTTP fetch time, including failed attempts |
| `trace_decode_seconds`, `decode_failed` | Time and failure flag for the last attempted decode |
| `pool_wait_seconds` | Time spent acquiring a connection for the block write |
| `transaction_seconds` | Time from starting the transaction through commit or error, including lock wait |

The corresponding `stage` labels on `indexer_block_stage_duration_seconds` are
`trace_fetch`, `trace_decode`, `pool_wait` and `transaction`. The existing `write`
stage now covers connection acquisition and the transaction together, excluding
decode. Use `indexer_trace_bytes`, `indexer_trace_oversized_total` and
`indexer_trace_decode_failures_total` to distinguish large responses from
invalid reports.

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
`reindex-transfers` or `backfill-transfer-intents`. Neither `backfill-finality`
nor `requeue-transfer` takes the writer lock.

### Hasura timeouts

The [Hasura overlay](../docker-compose.hasura.yml) sets
`HASURA_STATEMENT_TIMEOUT_MS` to 30000 milliseconds by default. It passes
the value to PostgreSQL through [`PGOPTIONS`](https://www.postgresql.org/docs/18/libpq-envars.html)
on new Hasura connections. This includes metadata operations made by Hasura.
The writer, migrations and metrics refresh keep their own settings.

PostgreSQL [cancels the statement](https://www.postgresql.org/docs/18/runtime-config-client.html#GUC-STATEMENT-TIMEOUT)
even if the HTTP client has already disconnected. A row limit alone can leave
PostgreSQL walking and sorting a large block history. The timeout applies to
each statement separately and does not cap memory or concurrent requests.

Use a positive integer in milliseconds. Zero disables the deadline. Recreate
only Hasura to replace its connection pool after changing the value.
For a separate deployment, set `PGOPTIONS=-c statement_timeout=30000` on
the Hasura service. An explicit `options` parameter in the database URL
takes precedence, so include the timeout there if that parameter is present.
Verify `SHOW statement_timeout` through the Hasura source, since a separate
`psql` session can have a different value.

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
| `SYNC_INTERVAL` | `5` | Idle and retry pause in seconds, also used between groups of catch-up pages |
| `SYNC_CATCH_UP_PAGES` | `4` | Maximum consecutive pages before a full pause (1–16). Set to 1 to wait after every page. |
| `BATCH_SIZE` | `100` | Heights requested per cycle (the Compose file uses `50`) |
| `BLOCK_PREFETCH` | `2` | Bounded block prefetch window (maximum 16) |
| `ANCESTOR_RECOVERY_STEPS` | `64` | Maximum ancestors walked by a single recovery pass |
| `FINALITY_RECENT_HEIGHTS` | `64` | Recent window for the finality sweep |
| `TRUST_EMPTY_BLOCK_SUMMARIES` | `false` | Accept [complete empty summaries](#empty-block-summaries) only from a verified observer |
| `MAINTENANCE_INTERVAL` | `60` | Validator, epoch and consensus refresh cadence while the cursor is idle |
| `ENABLE_ASI_TRANSFER_EXTRACTION` | `true` | Derive confirmed native transfers from replay reports. When `false`, store source-derived `unverified` transfers from standard client terms without replay requests. Startup is refused while the upstream `native_transfer_backfill_required` marker is set |
| `TRANSFER_REPLAY_WORKERS` | `0` | Synchronous by default. Set 1–8 to schedule durable replay independently of block prefetch. Requires native extraction. |
| `TRANSFER_REPLAY_BUDGET_BYTES` | `134217728` | Total retained response bytes divided equally among workers. At least one byte per worker, at most 2147483647 bytes. |
| `TRANSFER_REPLAY_ATTEMPTS` | `5` | Maximum attempts per hash, including the first (1–100). |
| `PENDING_DEPLOYS_NODES` | empty | Validator gRPC endpoints (`host:port`, comma-separated) whose deploy buffers form the pending view. Empty disables the poll |
| `PENDING_DEPLOYS_DIAGNOSTICS` | `false` | Enable [pending height diagnostics](#pending-height-diagnostics) when pending nodes are configured |
| `PENDING_DEPLOYS_INTERVAL` | `1` | Pending poll interval (maximum 10 when nodes are configured) |
| `PENDING_DEPLOYS_TIMEOUT` | `0.5` | Pending poll request timeout; must not exceed the interval |
| `RETENTION_ALERT_BLOCKS` | `50` | Alert when the cursor comes this close to the observer retention floor |
| `FAULT_TOLERANCE_THRESHOLD` | `0.67` | Consensus participation threshold for network statistics |

### Catch-up pacing

After a successful full page the writer can request the next one after
100 ms (or `SYNC_INTERVAL` if shorter). This requires the durable cursor
to advance by exactly `BATCH_SIZE` and remain below the observed finalized
height. An idle tip, partial page, failed request, unavailable sibling,
unfinished ancestor walk or failed maintenance keeps the full pause.
With the defaults a group of four pages has three short waits, then a
five-second pause. A page counts heights, including all their siblings.

Pages never overlap. Block prefetch, per-read delay, finality sweeps and
readiness keep their own limits. During catch-up validator maintenance runs
at most once per `SYNC_INTERVAL` after progress. Idle maintenance still uses
`MAINTENANCE_INTERVAL`. Synchronous replay stays in the commit path. With
workers, the writer resumes normal polling if any job predates the page,
has failed or stopped, or more than `BATCH_SIZE` jobs remain. This limits
acceleration under pressure while allowing independent branches to progress.

### Streaming rules

- The writer consumes heights through the last finalized block and keeps every
  served DAG sibling.
- The durable cursor advances only after a complete height.
- If a range reaches the observed finalized height, it must account for the
  exact finalized hash at that height. A sibling alone cannot advance the
  cursor. On an incomplete tip read the writer saves the expected height and
  hash under the `pending_finalized_block` key in `indexer_state` and retries through that
  height, even after a restart or a newer tip. The key is cleared once the
  cursor reaches the saved height.
- A retryable block body error holds the cursor. In synchronous mode, an
  invalid replay also holds it.
- An explicitly pruned body is recorded in the coverage ledger.
- A missing ancestor starts a bounded, checkpointed walk.
- In synchronous mode HTTP 410 stops the writer so an operator can select an
  observer that still has the history.

### Empty block summaries

The writer can reuse the nonempty deploy list from the finalized response
when the height stream supplies the same complete header in the same cycle.
Conflicting heights for a hash stop the page. A different header, a missing
list or an inconsistent deploy count falls back to `getBlock`. Required replay
reports and the durable queue work the same way for reused blocks.

Both wire profiles decode an absent `deployCount` as zero. Keep
`TRUST_EMPTY_BLOCK_SUMMARIES=false` unless every observer behind the endpoint
is verified to construct each served `LightBlockInfo` from the held body,
count every deploy and return the same metadata as `getBlock`. This includes
ordered parents, validator data, fault tolerance and per-hash finality.
Verify that contract again before an upgrade or a switch to another observer.
An incompatible observer can silently omit deployments and transfer history
when this option is enabled. Selecting a wire profile alone gives no such
guarantee.

With the option enabled, a complete non-genesis summary with zero deploys
can replace a full read. Incomplete summaries still need a full read. Empty
merges keep their parent dependencies. Pruned and unavailable entries retain
their normal handling.

## Durable transfer replay

Apply the [forward migration](../migrations/README.md) before starting the new
binary, even when keeping the default synchronous mode. To try the queue,
start with one worker per Indexer and measure the observer's spare capacity.
The [mixed workload](performance.md#durable-transfer-replay) also tests four workers.

Each non-genesis block transaction includes a job keyed by block hash. Jobs
store ordered deploy signatures and deployers in PostgreSQL. Genesis movements
stay in the block transaction. Empty blocks also wait for their parents, so
an empty merge cannot let a later response overtake an ancestor's call.
Deploys become readable before the corresponding transfers. An empty transfer
page during catch-up does not establish that no transfer occurred.

The writer lock allows one dispatcher. Each worker fetches and decodes at most
one report at a time, outside PostgreSQL transactions. There is no queue of
downloaded reports. The per-response limit is the smaller of
`TRACE_MAX_RESPONSE_BYTES` and the byte budget divided by the worker count,
rounded down. With workers enabled, `GET /status` reports that limit in
`transfer_replay.worker_response_limit_bytes`. It covers retained wire bytes, including streamed
bodies. Allow extra memory for transport buffers, decoding and database rows.
Monitor disk usage separately as job metadata grows during an outage.

Read `transfer_replay` in `GET /status`. `pending` includes active, blocked and
retrying work. `stopped` counts exhausted and gone jobs. `sample` lists up to
ten outstanding hashes, prioritizing stopped jobs. `lag_blocks` counts cursor
heights from the earliest unfinished job. A drained queue can still have
`partial=1` due to a skipped prefix, pruned body or unverified history.
`complete_through` never crosses the earliest of these gaps or unfinished jobs.
It is -1 for an unknown prefix and null before the first cursor or with
extraction disabled. Monitor `indexer_transfer_replay_jobs`,
`indexer_transfer_replay_lag_blocks`, `indexer_transfer_replay_partial` and
`indexer_transfer_replay_oldest_seconds` together.

If a parent enters the queue after a worker selects a child, the child stays
pending without spending a retry. Completing the parent makes the child
eligible again once all other parents have finished.

Retry delays start at one second, double and cap at 60 seconds. HTTP 410 stops
the hash immediately as `gone`. Other failures stop at the attempt limit as
`exhausted`. After restoring the report, selecting a suitable observer or
adjusting the response budget, run `asi-chain-indexer requeue-transfer BLOCK_HASH`.
This resets a stopped job and can run alongside the writer. Discover all stopped
hashes with the following read-only query.

```sql
SELECT block_hash, block_number, state, failure, attempts
FROM transfer_replay_jobs WHERE state IN ('gone', 'exhausted')
ORDER BY block_number, block_hash;
```

The ledger update and job deletion commit together. Restart with workers
enabled after interruption. Drain all jobs before switching to synchronous
mode, disabling extraction, running `backfill-transfer-intents` or running
`reindex-transfers`. The latter two commands also require a stopped writer.
Use `reindex-transfers` with an observer that serves the required reports to
verify previously indexed blocks. Repair preserves known missing history.
If repair changes transfers outside the scheduled metrics lookback, run the
[historical bucket rebuild](../migrations/README.md) for the repaired interval
before relying on aggregated counts.

## HTTP API, metrics and cache

| Variable | Default | Description |
| --- | --- | --- |
| `MONITORING_PORT` | `9090` | HTTP API and metrics listener |
| `ENABLE_HEALTH_CHECK` | `true` | Serve `/health`, `/ready`, `/readiness`, `/status` and read endpoints |
| `ENABLE_METRICS` | `true` | Serve `/metrics` and `/api/stats/network` |
| `READ_CACHE_ENABLED` | `true` | Cache `/status` counts and transfer pages between blocks. Concurrent status requests share a count query until invalidation. Each request still reads the current cursor and replay coverage. |
| `READ_CACHE_MAX_ENTRIES` | `256` | Read cache capacity |
| `LOG_LEVEL` | `INFO` | Log level for the crate target |
| `LOG_FORMAT` | `json` | `json` or plain text |

### Pending height diagnostics

Set `PENDING_DEPLOYS_DIAGNOSTICS=true` and configure `PENDING_DEPLOYS_NODES`.
Use `GET /api/pending-deploys/{sig}/height` with the lowercase hex signature
from `pending_deploys.sig`. The endpoint returns 404 when disabled, when the
signature is absent, or as soon as the indexer has recorded its inclusion.
An included deploy can still appear in a validator's buffer. When enabled,
the endpoint sends `Cache-Control: no-store` on both 200 and 404 responses.

For example, a deploy signed with `validAfterBlockNumber = 120` must wait for
a proposal strictly above 120. The current `getPendingDeploys` RPC exposes
the signed value and rejection flag only. A single holder can produce this
response even if another validator has reached height 140.

```json
{
  "valid_after_block_number": 120,
  "earliest_possible_height": 121,
  "is_rejected": false,
  "defer_reason": "unknown",
  "coverage_complete": true,
  "holders": [
    {"polled_at_ms": 1735689600500, "is_rejected": false, "observation": null}
  ]
}
```

`earliest_possible_height` describes only the signed height check. It is
`null` for a missing or negative bound or if adding one exceeds a signed
64-bit height. The usual API rule for large integers applies. Each entry in
`holders` describes one validator that returned the signature. Entries omit
validator addresses and follow the configured node order, skipping nodes
without a copy. Stable positions can link holders across signatures and
polls, so this endpoint provides no anonymity guarantee. The merged
rejection flag stays false if any holder reports a fresh-buffer copy.

`coverage_complete` describes buffer coverage. Every configured validator
must return a complete snapshot in the same poll and the holders must agree
with the stored bound. A failed poll can retain a cached buffer for up to
30 seconds, but cached or truncated coverage cannot establish a reason.
The endpoint reads local state and makes no node requests. Observations live
in memory and do not trigger database writes or change pending counts.

#### Optional validator evidence

To report a reason, a validator or a trusted adapter with access to its
proposer must supply the Indexer's optional `x-asi-pending-observations-v1`
gRPC response metadata on that validator's `getPendingDeploys` call.
Current nodes do not emit this extension. Send one ASCII JSON array of at
most 8 KiB (8,192 bytes) with unique signatures, for example

```json
[{"sig":"ab","observation":{"observed_at_ms":1735689600000,"proposal_height":120,"decision":"height_deferred"}}]
```

Use the validator's actual observation time in Unix milliseconds and the
proposal height for that deploy, an explicit selection decision
(`height_deferred`, `selected` or `other`), or both. The Indexer matches
each signature only within the responding validator's buffer. The 8 KiB
limit leaves room for other headers within the client's 16 KiB HTTP/2
header list. The Indexer ignores malformed, duplicate or oversized evidence
when the response reaches it. Exceeding the transport limit for all headers
combined can fail the entire poll for that validator.

`defer_reason` is `height` only with complete coverage and fresh, consistent
evidence from every holder. Each must report a non-rejected copy and either
a proposal height at or below the signed bound or an explicit height deferral.
Both fields must agree when present. Missing evidence, observations at least
30 seconds old or later than receipt, and mixed outcomes leave the reason
`unknown`. Chain tip, cursor and finalized heights never enter this decision.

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
