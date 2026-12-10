# ASI Chain Indexer

The indexer reads ASI Chain node gRPC and HTTP APIs, stores blocks and native-token
activity in PostgreSQL, and exposes data through Hasura GraphQL and an aiohttp API.
It uses SQLAlchemy ORM and asyncpg directly; no external node CLI is required.

This branch also includes a standalone Rust Indexer using the same PostgreSQL
schema and Hasura metadata. See the [build, local startup and benchmark guide](rust/indexer/README.md).

This README describes the integration branch, `dev`. Use the files at your selected
revision as the configuration and dependency references. A feature PR or a published
image may contain different behavior; verify its source before deployment.

## Architecture

```text
┌──────────────────────────────────────────────────────────────┐
│ ASI Chain observer node                                      │
│ Blocks, deploys, validator observations and replay reports   │
└──────────────────────┬───────────────────────────────────────┘
                       │
                       │ gRPC + HTTP (configured node ports)
                       ▼
┌──────────────────────────────────────────────────────────────┐
│ Node API client                                              │
│ gRPC block/deploy reads; HTTP validators and replay traces   │
└──────────────────────┬───────────────────────────────────────┘
                       │
                       │ in-process calls
                       ▼
┌──────────────────────────────────────────────────────────────┐
│ Python indexer service                                       │
│ Block synchronization and deploy processing                  │
│ Native call/result correlation and successful transfers      │
│ Validator observations, network statistics and sync cursor   │
└──────────────────────┬───────────────────────────────────────┘
                       │
                       │ asyncpg / SQLAlchemy
                       ▼
┌──────────────────────────────────────────────────────────────┐
│ PostgreSQL database                                          │
│ blocks, block_parents, deployments, pending_deploys          │
│ transfers, native_transfer_calls, native_transfer_results    │
│ validators, validator_bonds, block_validators                │
│ balance_states, network_stats, epoch_transitions             │
│ indexer_state                                                │
└──────────────────────┬───────────────────────────────────────┘
                       │
                       │ tracked tables, views and SQL functions
                       ▼
┌──────────────────────────────────────────────────────────────┐
│ Hasura GraphQL engine                                        │
│ DAG relationships, exact-amount queries and live updates     │
└──────────────────────┬───────────────────────────────────────┘
                       │
                       │ GraphQL over HTTP / WebSocket
                       ▼
┌──────────────────────────────────────────────────────────────┐
│ Client applications                                          │
│ Explorer, wallet and other consumers                         │
└──────────────────────────────────────────────────────────────┘
```

The indexer also exposes its own HTTP data, status and Prometheus endpoints on
port 9090. The metrics sidecar refreshes PostgreSQL network metric buckets; it
does not sit between the indexer and Hasura. See [API and monitoring](#api-and-monitoring)
for these paths and the metadata requirements for lifecycle queries.

For runtime versions, dependency pins and lock maintenance, see
[DEPENDENCIES.md](DEPENDENCIES.md).

The service stores blocks by hash and retains ordered parent edges, deploys,
validator observations, pending deploy snapshots, exact amounts, native call/result
history and a sync cursor. Successful native movements come from replay reports,
including calls completed by a later deploy. Pending/rejected calls remain separate
from successful ledger totals. Hasura exposes relationships, SQL views and live
queries; the metrics sidecar refreshes network metric buckets every three minutes.

## Node compatibility and exact amounts

Configure a read-only observer with the gRPC service described by [protos/](protos/),
HTTP APIs, retained replay state and phase-marked `/reporting/trace` responses for
the standard SystemVault contract. Transfer extraction requires these reports;
missing, mismatched or unsupported reports cause retry rather than source-regex
fallback. A reachable node alone does not establish compatibility.

Raw token amounts are checked Python integers stored as uint256-range
`NUMERIC(78,0)`. Human-readable amounts use exact decimal strings. Keep
`HASURA_GRAPHQL_STRINGIFY_NUMERIC_TYPES=true` and preserve strings in consumers.

Python, Docker Compose and the environment examples default
`NATIVE_TOKEN_DECIMALS` to **18** for the ASI network.
Set `NATIVE_TOKEN_DECIMALS` explicitly to the chain's actual precision, including
**8** for legacy eight-decimal chains. This setting must match node token metadata;
choosing the uint256 wire profile does not choose the token's precision.
Startup checks the configured precision. Legacy nodes without token metadata
support the eight-decimal profile. Each row retains its recorded precision;
changing the setting does not rescale historical balances or change the chain
denomination.

The default wire contract is `uint256`. For legacy nodes, explicitly select
`NODE_PROTOCOL_PROFILE=classic` at build and runtime:

| Profile | Pinned node schema | Monetary wire fields |
|---|---|---|
| `uint256` (default) | [merged #881 at 6233501](https://github.com/F1R3FLY-io/f1r3node-rust/commit/6233501064492d0cac9c7ebc598daf70c501a215) | Decimal-string stakes/prices/`amountRaw`; 32-byte big-endian pending deploy prices; no exact-transfer flags |
| `classic` (explicit legacy profile) | [#896 at 92903a1](https://github.com/F1R3FLY-io/f1r3node-rust/commit/92903a1d81c49fa0a035fb7ee729002e38428280) | Legacy int64 stakes/prices; exact transfer negotiation and authoritative `amountRaw` |

This includes the exact-transfer and replay-history hardening from
[#22](https://github.com/asi-alliance/asi-chain-indexer/pull/22). Missing or malformed
compact transfer amounts stay unknown; replay remains authoritative for the ledger.
Signed rejected attempts are preserved, including requests outside uint256.
`GRPC_MAX_RECEIVE_MESSAGE_BYTES` bounds responses (default 64 MiB, range 1–2147483647).

For the default uint256 image and local Compose installation:

```bash
docker compose build indexer
# After the reviewed database/metadata upgrade:
docker compose up -d --force-recreate indexer
```

Standalone `docker build .` and local `make protos PYTHON=python` also default to
uint256 when `NODE_PROTOCOL_PROFILE` is unset. Compose honors an existing profile
selection in `.env`.

For a legacy node, set `NODE_PROTOCOL_PROFILE=classic` in `.env` before the Compose
build and keep it set for runtime. For a standalone legacy image, use
`docker build --build-arg NODE_PROTOCOL_PROFILE=classic .`. For local Python, export
`NODE_PROTOCOL_PROFILE=classic` before both generating bindings and running the
indexer. The legacy profile keeps the existing `classic` name.

Rebuild the image or regenerate bindings when changing profiles. A runtime override
alone cannot change compiled bindings. The image retains its build profile as the
runtime default. An environment/binding mismatch fails immediately. Monetary
messages reject incompatible wire fields on every read, including after a node
schema switch or reconnect; rejected blocks cannot advance the sync cursor.
Select by source revision, not by a guessed version or token precision.
See [schema provenance](protos/README.md).

Migration 004 widens included and pending `phlo_price` to checked `NUMERIC(78,0)`.
Apply it once with writers stopped; then reload Hasura metadata so prices become
`numeric` GraphQL strings. Consumers with typed `bigint` price filters must adapt.
The migration preserves historical values and per-row precision. Heights, timestamps,
phlo limits and gas counts retain their existing bounded types.

Validator refreshes read finalized stakes over gRPC independently of HTTP activity
membership. When HTTP membership is unavailable, stakes and recorded precision
still refresh while existing activity statuses are preserved. New validators
start as `bonded`; a successful HTTP response can update their activity status.
Stored validators that are not in the finalized bond set become `inactive`. If such
a validator bonds again, the next refresh sets `active` or `bonded` (`bonded` when
HTTP membership is unavailable). A failed finalized-block read, or a finalized
block without bonds, is not treated as membership evidence: stored statuses and
stakes are kept unchanged until a later refresh reads a non-empty bond set.

`python analyze_transfers.py` reads successful ledger transfers, including
`genesis_mint` and `genesis_bond` records, through Hasura
using `HASURA_URL` (default `http://localhost:8080/v1/graphql`) and an optional
`HASURA_ADMIN_SECRET`. It paginates by transfer ID, rejects GraphQL errors, and
computes exact totals and net flows from `amount_dust` and each row's recorded
`token_decimals`. Detailed output retains fractional units; averages use exact
fractions. These net flows exclude fees and are not wallet balance snapshots.

Before release, validate a pinned fresh-state #881 observer with a funded wide
transfer through ingestion, SQL and GraphQL. Protocol fixtures and database tests
do not replace that live acceptance. Switching this setting does not migrate node
state, authorize a chain reset, or select the cost-accounting protocol.

A pending deploy disappearing from a node buffer is not proof of successful
execution or finality. Block heights can have multiple DAG siblings; preserve every
block hash and ordered parent link. [DAG.md](DAG.md) contains a dated research
snapshot: its old branch-status table is historical, not a current feature inventory.

### Classic exact-transfer compatibility and replay history

The historical `classic` profile requests `exactTransferAmounts=true` on every
full-block read, including finalized bonds and deploy lookup. It preserves the
legacy integer `amount`; use canonical signed `amountRaw` text whenever known.
Without `amountRaw`, legacy values convert directly to text except ambiguous `-1`,
which remains unknown. A malformed exact field also becomes `None`, with a warning
containing only its character count, and never falls back to the legacy amount.
The `uint256` profile uses field 6 directly and sends no exact-transfer flags.

Unknown compact amounts do not bypass replay processing. Non-genesis blocks with
deploys still require valid phase-marked reports before ledger writes and cursor
advancement. Old nodes can omit BigInt transfers from compact summaries; source
terms and compact summaries never replace execution-derived ledger movements.
Signed rejected requests retain every digit through persistence and later result
correlation, including values above Python's 4,300-digit conversion limit, without
changing that limit or rounding with the Decimal context. There is no size
maximum: the stored `requested_amount` stays canonical decimal text. The binary
to decimal conversion is subquadratic (about 0.8 s for 2,000,000 digits) and runs
in a worker process for values above 2^16 bits, so `/health` and metrics keep
answering while such a block is indexed. Later blocks compare the stored text and
never convert it back. Successful movements still require a positive uint256 amount.

Classic #896 acceptance must use its pinned historical node: compare the legacy
range error with the exact response for the same wide transfer. Current #881
acceptance uses the explicit `uint256` profile and migration 004 instead. Neither
fixture suite establishes funded acceptance against a running node. The separate
cost-accounting schema also requires its own selected source and reconciliation.

## Fresh local installation

These commands initialize a **new, disposable local installation**. Existing
installations must use the [upgrade procedure below](#existing-installations).
Prerequisites are Docker with Linux containers, Docker Compose, Bash and curl;
the Hasura setup script also uses standard Unix utilities. Containers need access
to their image/package repositories during builds and sidecar initialization.

```bash
git clone --branch dev https://github.com/asi-alliance/asi-chain-indexer.git
cd asi-chain-indexer
cp .env.example .env
```

Edit `.env` before starting. `.env.example` and `.env.template` use the
database credentials of the local Compose file. For the unmodified local
Compose file, use this shape:

```dotenv
NODE_HOST=observer.example.org
GRPC_PORT=40401
HTTP_PORT=40403
DATABASE_URL=postgresql://indexer:indexer_pass@postgres:5432/asichain
HASURA_ADMIN_SECRET=replace-with-a-long-random-secret
HASURA_BASE=http://localhost:8080
NATIVE_TOKEN_DECIMALS=18
```

Replace the observer hostname and verify the node's actual host port mappings.
The node's standard external gRPC/HTTP container ports are 40401/40403; the indexer's
legacy Python defaults and `.env.example` still use 40452/40453. Set both ports
explicitly for your node. Inside the indexer container, `localhost` refers to
that container. Use a reachable observer address or the appropriate host gateway.

The checked-in Compose file is a local example: database credentials are also
hard-coded in PostgreSQL and Hasura settings, and host ports 5432/8080/9090 are
published. Before remote use, review credentials, bind addresses, firewall rules,
Hasura public permissions and console exposure together. Keep admin secrets and
Mattermost webhook URLs out of browser assets, Git and logs.

```bash
docker compose config --quiet
docker compose up -d --wait --wait-timeout 180 postgres hasura metrics-cron
bash scripts/full-init-hasura.sh
docker compose up -d --build indexer
docker compose ps
curl -fsS http://localhost:9090/status
```

PostgreSQL runs SQL migrations 000-008 only when initializing an empty volume.
The Hasura script changes metadata and permissions; use it for a fresh installation,
not as a read-only probe or a replacement for reviewing existing custom metadata.
[deploy.sh](deploy.sh) validates configuration before startup and metadata
initialization. It prints the selected wire profile and precision without printing
required environment values. Avoid its destructive `--clean` option for retained data.

| Local service | Address / storage |
|---|---|
| Indexer HTTP API | `http://localhost:9090` |
| Hasura GraphQL | `http://localhost:8080/v1/graphql` |
| Hasura console | `http://localhost:8080/console` |
| PostgreSQL | host port `5432`; Compose service `postgres:5432` |
| PostgreSQL volume | `postgres18_data` mounted at `/var/lib/postgresql` |

The volume is scoped to the Compose project. PostgreSQL 18's default PGDATA here
is `/var/lib/postgresql/18/docker`. The metrics sidecar has no healthcheck;
container startup is not proof of successful indexing or metric refresh.

### Public API benchmark

The public role exposes aggregates on `blocks`, `deployments`, `transfers`,
`pending_deploys`, `transaction_history_view` and `block_heights_view`. The raw
native-transfer lifecycle aggregates stay hidden. Migration 008 adds
`block_heights_view` and `pg_trgm`/prefix indexes for the supported search shapes.

The repository includes two disposable-data helpers:

```bash
# 1,000,000 blocks, 500,000 deployments, 500,000 transfers by default when
# invoked with these explicit settings.
python scripts/seed_benchmark_data.py --heights 500000 --siblings 2 \
  --deployments-per-block 1 --transfers-per-block 1

# Public role, no admin secret. Add --indexer http://localhost:9090 to probe
# /status and /metrics when a local indexer is running.
python scripts/benchmark_public_api.py --hasura http://localhost:8080/v1/graphql \
  --iterations 20 --concurrency 20 --search-pattern '%seed%'
```

The scripts only target a disposable database. Clean a seeded run with
`--clean --run-id <id>`. The measured 2026-11-27 results and query plans are in
[docs/benchmarks/public-api.md](docs/benchmarks/public-api.md).

## Existing installations

Read [POSTGRES_UPGRADE.md](POSTGRES_UPGRADE.md) and the
[migration and history-repair guide](migrations/README.md) before rollout.

- Back up the actual database and Hasura metadata, stop writers and rehearse
  the upgrade. PostgreSQL 14 data requires dump/restore into a new PostgreSQL 18.6
  cluster; retain the old volume and matching images for rollback.
- If your legacy installation relied on the implicit `classic` profile, pin
  `NODE_PROTOCOL_PROFILE=classic` in `.env` **before rebuilding**, and keep it set
  for runtime. Explicitly set `NATIVE_TOKEN_DECIMALS=8` for an eight-decimal chain;
  Python, Compose and `deploy.sh` now default to `uint256` and 18 decimals when
  these settings are absent. The deploy wrapper validates the selected settings
  and Compose configuration before changing containers, including with `--clean`.
  For standalone Docker, build with `--build-arg NODE_PROTOCOL_PROFILE=classic`;
  for local Python, set the profile before both generating bindings and running.
  Select both settings from the node contract and metadata before a coordinated
  upgrade. Rebuilding or changing defaults does not rescale stored amounts.
- On an empty database, `python -m src.migrate upgrade` applies tracked revisions
  000-008. For an existing unversioned SQL schema, inspect its actual level, use
  `python -m src.migrate adopt --revision REVISION` once, selecting its actual
  revision from `000`, `001`, `002`, `003`, `004`, `005`, `006`, `007` or `008`, then run
  `python -m src.migrate upgrade`. A database already tracked at
  003, 004, 005, 006 or 007 upgrades to 008. Compose restarts and SQLAlchemy `create_all()` do not upgrade
  existing schemas. See the migration guide for validation and backup requirements.
- Migration 008 backfills `block_heights` from the existing blocks, but
  `blocks.block_size` stays `NULL` for rows indexed before the new code and not
  processed again. The Explorer shows `N/A` for those rows; newly indexed or
  re-indexed blocks carry the node-reported size.
- Populated databases marked for native-transfer backfill must complete
  `python -m src.reindex_transfers` with writes stopped. Do not manually clear
  the repair flag. Repair preserves blocks, the sync cursor and recorded precision.
- Review/reload Hasura metadata, then validate actual consumer queries,
  subscriptions, exact balances, cursor progress and metrics before resuming access.
  After migration 008, apply the reviewed public metadata with
  `scripts/full-init-hasura.sh` (or the equivalent Metadata API calls in
  [migrations/README.md](migrations/README.md)); `reload_metadata` alone does not
  track `block_heights_view` or grant `blocks_aggregate`.
- After migration 008, run `python scripts/backfill_deployment_actions.py --dsn
  "$DATABASE_URL"` once with writes stopped to classify historical deployments.
  New rows are classified during ingest.

Do not use `docker compose down -v`, `deploy.sh --clean`, `make docker-reset`
or `python -m src.main --reset` as an upgrade procedure. These can delete data;
ORM table recreation also does not replace the SQL views, functions and triggers.

## Block finality and historical backfill

The indexer checks each stored `unfinalized` block hash with the observer's
`isFinalized` gRPC method. Siblings at the same height can finalize at different
times, including blocks without deploys. Only a positive verdict promotes a row.
The existing migration 008 trigger updates the finalized count served by Hasura;
pre-008 databases have no `block_heights_view` to refresh.

Two background sweeps cover the most recent `FINALITY_RECENT_HEIGHTS` indexed
heights (default 64) and the older history independently. The history sweep
walks each historical range newest-first. Each sweep checks up to 16 hashes per batch and pauses between
batches. The finalized tip bounds the upper end of the range. A sibling below
that tip can still need promotion. Each historical pass covers up to 512 heights
and checkpoints the next window in PostgreSQL. After reaching genesis it starts
again at the recent-window boundary. The sweep state is published in
`block_finality_status` and
`block_finality_history_status` and appears under `block_finality` in `/status`.
New metrics: `indexer_block_finality_verdicts_total{verdict}` and
`indexer_block_finality_promotions_total`.

To audit or repair an existing database using the configured observer, run
the following commands from the matching Compose project:

```sh
docker compose run --rm --no-deps indexer python -m src.backfill_block_finality --dry-run
docker compose run --rm --no-deps indexer python -m src.backfill_block_finality
```

Each command makes one ascending pass through the highest stored height at
startup. Use inclusive `--from-height` and `--to-height` to limit the range and
`--batch-size` to set the maximum hashes per commit (default 16). The summary
line is:

```text
checked=N confirmed=N updated=N unfinalized=N unavailable=N unknown=N
```

`checked` counts hashes queried, `confirmed` counts positive verdicts,
`updated` counts rows actually promoted, `unfinalized` counts negative verdicts
for hashes known to the observer, `unknown` counts hashes the observer explicitly
reports missing, and `unavailable` counts failed or inconclusive reads. Only `unavailable > 0` gives a nonzero
exit code; a negative verdict is not an error. A read error leaves that hash
eligible for a later run, and completed batches are committed independently. An
interrupted command can be rerun alongside the worker. Both update only rows
still marked unfinalized. An unknown verdict leaves the stored status intact.
Use an observer retaining that DAG to verify it. The backfill
reads and writes block finality without moving the sync cursor or replaying
deploys.

## Configuration

[.env.example](.env.example), [src/config.py](src/config.py) and
[docker-compose.yml](docker-compose.yml) define different layers: Python defaults,
environment values and the variables actually passed into containers. For example,
`BATCH_SIZE` defaults to 100 in Python and 50 in Compose and both templates.
`.env.example` lists the Python-only settings that Compose does not pass to the
container, for example `MONITORING_PORT` and `DATABASE_POOL_TIMEOUT`.

Important settings include `NODE_HOST`, `GRPC_PORT`, `HTTP_PORT`,
`NODE_TIMEOUT`, `GRPC_MAX_RECEIVE_MESSAGE_BYTES`, `DATABASE_URL`, `DATABASE_POOL_SIZE`, `SYNC_INTERVAL`,
`BATCH_SIZE`, `START_FROM_BLOCK`, `FINALITY_RECENT_HEIGHTS`, `BLOCK_PREFETCH`,
`TRACE_WORKERS`, `NATIVE_TOKEN_DECIMALS`, `ENABLE_ASI_TRANSFER_EXTRACTION`,
`PENDING_DEPLOYS_NODES`, `READ_CACHE_ENABLED` and `READ_CACHE_MAX_ENTRIES`.
The indexer writes blocks one at a time, in height order. While it writes a
block, it reads the details and the replay trace of up to `BLOCK_PREFETCH` later
blocks of the batch (default 2; 0 reads each block after the previous write).
`TRACE_WORKERS` worker processes (default 2) parse the traces. When more traces
wait for a worker, the lowest height gets the next free worker. A parse that
already runs continues after its read is cancelled, and its worker stays taken
until it ends. A worker holds a complete parsed trace in memory: about 0.6 GB for
a 23 MB trace. The memory limit of the indexer container must allow
`TRACE_WORKERS` of these at a time. See
[Block throughput](#block-throughput) for the measured effect of both settings.

`ANCESTOR_RECOVERY_STEPS` sets the shared work budget for missing-parent
recovery in one sync cycle (default 64, minimum 1). A step visits one block:
it can discover missing parents, write a ready block, or skip a block already
committed. A block with unresolved parents generally needs a second visit.
The indexer checkpoints unfinished hashes, height bounds and traversal flags
in PostgreSQL and resumes them before the next height scan, including after
a worker restart. Block bodies and replay reports stay out of the checkpoint.
The height cursor advances only when the regular scan completes the height.

A child previously seen in a height scan is recovered by hash even if a later
range response omits it. A missing or invalid ancestor keeps the cursor pinned,
unless the observer reports that ancestor as permanently pruned. Parent checks
also apply with `ENABLE_ASI_TRANSFER_EXTRACTION=false`. This mode stores blocks,
deploys and parent edges without fetching transfer replay reports. With partial
history, the writer may look up a missing parent's height by hash during its
transaction to determine whether it predates `START_FROM_BLOCK`.

### Retention-swept observers

The observer can delete block bodies while the height map of the DAG still names
them. `getBlocksByHeights` reports those hashes only when the query opts in with
`include_missing`, as node PR
[#1097](https://github.com/F1R3FLY-io/f1r3node-rust/pull/1097) defines:

- `pruned`: the retention sweep has advanced past the height. The body is
  permanently gone on that observer.
- `unavailable`: the body is missing but the sweep has not reached the height.
  A retry may succeed.

The indexer requests the opt-in and applies one coverage rule per height:

1. A height is covered when every hash the observer reported for it was either
   indexed or permanently pruned there.
2. Any `unavailable` hash, failed write or unclassified gap keeps the height
   uncovered; the cursor stays below it and the batch is retried.
3. An observer that ignores the opt-in (before #1097) answers with served
   blocks only, and the cursor keeps the older behaviour: it never advances
   past a height it cannot see.
4. A fully pruned height may be passed. A height that mixes served and pruned
   siblings is covered by the served blocks; the pruned hash is still recorded.
5. A stored block whose ancestry crosses a pruned body is indexed normally but
   recorded as degraded with the missing parent hashes. Transfer reconciliation
   is not invented across the gap.

The ledger of pruned hashes, the highest reported prune floor and the degraded
blocks is bounded and stored in the `indexer_state` row `block_coverage`; it
survives restarts and is summarized by `GET /status` under `coverage`. The
parent of the lowest served block in a page lies outside the requested range, so
an unindexed parent that is not in the ledger is classified once through
`GET /api/block/{hash}`: only `410 block_pruned` is treated as permanent, and
the hash joins the ledger's `classified_hashes` list (that answer names no
height) as well as the block whose ancestry crosses it. A
`503 block_unavailable` (or any other answer) stays retryable. The live set of
pruned hashes mirrors the ledger, so trimming the row also bounds it.

#### Requirements for a complete history

Body pruning is not reversible from this side, and a height the indexer never
reads becomes a permanent `pruned` gap. Choose one of two deliberate modes for
the observer that the indexer reads:

- **Archive observer.** Set `casper.enable-block-store-gc = false` on the node.
  Keep `enable-history-pruning` and the `enable-cold-gc-*` options off as well
  when historical blocks must produce replay-derived native transfers. This is
  the only mode that serves a complete history to an indexer started at any
  time.
- **Streaming observer.** Start the indexer at genesis, so block 0 still yields
  the genesis bonds and allocations, and keep it inside the observer's retention
  window. With the shipped node defaults the sweep deletes a finalized body once
  it sits more than `max-parent-depth` (25) +
  `mergeable-channels-gc-depth-buffer` (10) + `deploy-lifespan` (300) = 335
  heights below the lowest active validator's finalized view (the local LFB when
  every validator is current), and it runs on the
  `mergeable-channels-gc-interval` pass, every 5 minutes. Lag inside that margin
  loses nothing; a longer lag turns the missed heights into permanent `pruned`
  gaps.

A node restored from an approved block above genesis (`disable-lfs` is `false`
by default, so a new node joins at the last finalized state), or otherwise
started without the height history, cannot answer for heights below its restore
point: those heights are neither `pruned` nor `unavailable`, so a fresh indexer probes the
boundary and exits with an actionable error. Use an archive observer for
complete history, or use the suggested `START_FROM_BLOCK` to accept a partial
history without earlier allocations. The indexer never skips this gap automatically.

Every 30 seconds the indexer samples the HTTP by-height envelope for the current
`pruneFloor`. The gauge `indexer_retention_margin_blocks` is the covered cursor
minus that floor. A value below `RETENTION_ALERT_BLOCKS` (default 50) raises a
separate alert once pruning has advanced. A negative margin means the cursor is
already behind the floor. An unavailable floor or cursor produces NaN.
The `observer_identity` object in `/status` retains the current and previous
network/shard/peer ID and the time of the last change. Reusing the same peer
key on the same network and shard cannot be detected from this identity alone.

Historical transfer extraction requires replay state. The indexer rejects a
trace HTTP 410, increments `indexer_replay_history_gone_total` and stops with
the cursor before the incomplete block. Resume against an archive observer
with history pruning and cold GC disabled. Other trace failures remain retryable.

Inspect an unfinished recovery in the indexer database with:

```sql
SELECT value::jsonb AS recovery_path, updated_at FROM indexer_state
WHERE key = 'ancestor_recovery_path';
```

The first entry identifies the child and the last identifies the next block to
visit. Each entry contains the hash, exclusive upper height bound and a flag
indicating whether the parents were already scheduled. Restore access to the
missing data and the indexer retries automatically. If you need to discard the
saved walk and rescan from the durable cursor, stop the indexer writer, record
the path, run the following statement, then restart the writer:

```sql
DELETE FROM indexer_state WHERE key = 'ancestor_recovery_path';
```

Committed blocks and the height cursor are preserved. A rescan can rediscover
the same missing parent. A child omitted from subsequent scans can be missed
after its saved path is cleared.

Choose a budget using measured cycle duration, observer load and trace-worker
memory on representative blocks. Smaller budgets give other periodic work a
turn sooner. Larger budgets reduce the number of waits between cycles. A
single deploy report can dominate a cycle, so the step count alone cannot
guarantee a time or memory limit.

`START_FROM_BLOCK` is an initial-history boundary, not a
command to discard the existing cursor or reindex stored history.

Mattermost alerts are disabled by default. Enabling `ALERTS_ENABLED` requires
`MATTERMOST_WEBHOOK_URL`; see the template for throttling and failure thresholds.
Never log or publish webhook values. Configuration is loaded at process startup.
After editing Compose environment values, recreate the affected service:

```bash
docker compose up -d --force-recreate indexer
# After code/protobuf/dependency changes:
docker compose up -d --build indexer
```

A plain `docker compose restart` does not replace the container's environment.

### Pending deploys

A deploy waits only in the deploy buffer of the validator that received it.
Nodes do not gossip deploys, and an observer (read-only node) rejects them, so
an observer's buffer is always empty. `PENDING_DEPLOYS_NODES` lists the gRPC
addresses (`host:port`, comma-separated, IPv6 in brackets) of every validator
that clients send deploys to. With an empty list the feature is off: the
indexer deletes the `pending_deploys` rows and the `pending_deploys_status`
state, and explorers hide their pending view.

A separate task reads all listed validators every `PENDING_DEPLOYS_INTERVAL`
seconds (0.2 to 10 when enabled, default 1, independent of `SYNC_INTERVAL`), with a
`PENDING_DEPLOYS_TIMEOUT` (default 0.5 s, at most the configured interval) per read. A deploy stays in a buffer
only until its validator proposes, so a slower read misses most deploys.
The task merges the buffers by signature and writes `pending_deploys` only
when the merged set changes; `fetched_at` is the time the indexer first saw
the deploy. On each refresh, the poller drops any unreachable validator’s
snapshot aged 30 seconds or more since its last successful read. Signatures
still present on another validator remain in the view. The
`indexer_state` row `pending_deploys_status` holds
`{"nodes", "reachable", "count", "total_available", "interval_ms"}` and is
updated on change and on a 10 s heartbeat. Its `updated_at` shows when the
poller last wrote status. When `reachable < nodes`, display the queue as
partial: cached entries may already have expired or been included. When
`reachable == 0`, no entries are confirmed by the current poll. `pending_deploys_total_available` keeps the total
before the per-node cap of 1000. Metrics: `indexer_pending_deploys`,
`indexer_pending_deploy_nodes_configured` and
`indexer_pending_deploy_nodes_reachable`. The counter
`indexer_pending_deploy_refresh_failures_total` increases for a refresh that
fails or reaches no validators. `indexer_pending_deploy_refresh_duration_seconds`
measures the last refresh, including database work. With Mattermost alerts
enabled, the poller signals an outage after `SYNC_STALL_THRESHOLD` consecutive
refreshes that fail or reach zero validators.

During rollout, set `PENDING_DEPLOYS_NODES` to every validator that accepts
deploys, verify that the indexer can read each external gRPC endpoint, and
deploy the explorer version that reads `pending_deploys_status` in the same
rollout. An empty list clears the pending view at startup.

## API and monitoring

| Endpoint | Behavior |
|---|---|
| `GET /health` | Basic HTTP-process response; does not check dependencies or sync progress |
| `GET /readiness` (alias `/ready`) | Checks a database query and a last-finalized-block read; returns 200 or 503 |
| `GET /status` | Database/cursor statistics, the last node observation of the sync loop, and the `coverage` summary of permanently pruned bodies; inspect the response content |
| `GET /metrics` | Prometheus exposition; the sync lag uses the last finalized height that the sync loop observed |
| `GET /api/blocks`, `/api/blocks/{block_number}`, `/api/blocks/search` | Block reads/search; a height is not a unique DAG identity |
| `GET /api/deployments`, `/api/deployments/{deploy_id}`, `/api/deployments/search` | Deploy reads/search |
| `GET /api/transfers`, `/api/address/{address}/transfers` | Successful ledger movements |
| `GET /api/address/{address}` | [Exact spendable balance and finalized block](API.md#get-apiaddressaddress). Requires a read-only observer at `NODE_HOST`. |
| `GET /api/validators`, `/api/stats/network` | Stored validator/network data |

Routes are defined in [src/monitoring.py](src/monitoring.py); there is no indexer
`/api/epochs` route. Hasura provides DAG relationships. Migration 003 defines the read-only
`native_transfer_lifecycle` SQL view with initiation/completion references and
pending, completed, rejected or coalesced outcomes. `full-init-hasura.sh` tracks
this view with public read access (no aggregations) and its relationships:
`initiation_deployment`, `completion_deployment`, `initiation_block`,
`completion_block`, `transfer`, and `deployments.native_transfer_calls` /
`deployments.completed_native_transfers`. Both array relationships return
lifecycle rows, that is call outcomes: a fork can record more than one outcome
for one call. The `native_transfer_calls` name comes from the older
`scripts/configure-hasura.py`. The raw call, result and alias tables stay
untracked. The older `scripts/configure-hasura.py` has hard-coded
connection/secret values and an additional `requests` dependency; do not run it
unchanged. Count movements from the transfer ledger, not lifecycle-row counts.

Exported metrics include `indexer_blocks_indexed_total`,
`indexer_deployments_indexed_total`, `indexer_transfers_extracted_total`,
`indexer_sync_lag_blocks`, `indexer_last_block_height`,
`indexer_sync_duration_seconds`, `indexer_node_request_duration_seconds`,
`indexer_block_stage_duration_seconds`, `indexer_event_loop_lag_seconds`,
`indexer_http_request_duration_seconds`, `indexer_pruned_block_hashes_total`,
`indexer_pruned_degraded_blocks_total` and `indexer_prune_floor_height`.

- `indexer_pruned_block_hashes_total` counts block bodies the observer reported
  as permanently pruned, whether the range walk named them at a height or the
  single-block route confirmed them. Only first sightings are counted; a rescan
  of the same height does not repeat them.
- `indexer_pruned_degraded_blocks_total` counts indexed blocks whose stored
  ancestry crosses a permanently pruned body.
- `indexer_prune_floor_height` is the highest retention floor the observer
  reported alongside a pruned body; it is NaN until the first such report.

- `indexer_sync_duration_seconds` records the time to index one batch of blocks.
- `indexer_node_request_duration_seconds{request}` records the node requests of
  the sync loop: `last_finalized_block`, `blocks_by_height`, `block` and `trace`.
- `indexer_block_stage_duration_seconds{stage}` records each stage of indexing
  one block: `details` (the `getBlock` request), `trace_fetch` (the download of
  the replay trace), `trace_queue` (the wait for a free trace worker),
  `trace_parse` (the parse and event extraction, timed inside the worker
  process), `write` (the transaction that writes the block, its deployments and
  transfers) and `validators` (the `block_validators` rows). With
  `BLOCK_PREFETCH` above 0, the read stages overlap the `write` of an earlier
  block.
- `indexer_http_request_duration_seconds` records the serving time of each HTTP
  request. Its `endpoint` label is the route template, for example
  `/api/address/{address}/transfers`, never the raw path. Unknown routes share
  the `unmatched` value. The timer starts when the handler runs, so the histogram
  does not include the time that a request waits for the event loop.
- `indexer_event_loop_lag_seconds` records that wait. A task sleeps for 0.1 s
  and records how much later than scheduled it wakes up. A request that arrives
  during a stall waits for up to the recorded lag before its handler runs.
Health/readiness/metrics success alone does not prove continuing finalization;
compare fresh observations over time. Only `/readiness` queries the node on each
request. `/status` and `/metrics` use the last finalized height that the sync loop
observed, so a scrape never calls the node more often than the sync loop. None of
these endpoints is an independent fleet monitor.

`indexer_node_reachable` is 0 before the first successful sync-loop read and after
a failed read. Then `indexer_sync_lag_blocks` is NaN, not a stale or default zero.
`indexer_chain_tip_height` and `indexer_chain_tip_observed_timestamp_seconds` keep
the last successful read. Alert on its age, for example
`time() - indexer_chain_tip_observed_timestamp_seconds > 120`, so that a sync cycle
stuck after an old read does not hide behind a lag of zero.

### Read cache

The indexer keeps an in-process read-through cache for three read paths: the
`blocks`, `deployments` and `transfers` counts of `GET /status`, `GET /api/transfers`
and `GET /api/address/{address}/transfers`. The cursor, the validator count and
all other endpoints are read live. `/health` and `/readiness` are never cached.

- Every block that the indexer processes drops all entries, right after the
  transaction that writes its blocks, deployments and transfers commits. This
  includes a backfill below the cursor. A detected reorg also drops all
  entries. There is no TTL.
- A read that overlaps a block commit is returned but not stored.
- At most `READ_CACHE_MAX_ENTRIES` results (default 256) are kept; the least
  recently used result is dropped first. A transfer page holds at most 100 rows.
- A cache failure falls back to a direct query. It never causes an error response.
- Set `READ_CACHE_ENABLED=false` to turn the cache off without a code change.
- The cache does not survive a restart and is not shared between replicas.
  Run `python -m src.reindex_transfers` only with indexer writes stopped, as
  documented; the restarted indexer starts with an empty cache.

Metrics: `indexer_read_cache_hits_total{endpoint}`,
`indexer_read_cache_misses_total{endpoint}`, `indexer_read_cache_evictions_total{reason}`,
`indexer_read_cache_errors_total{endpoint}`, `indexer_read_cache_entries` and
`indexer_read_cache_enabled`.

Latency target: p95 of 50 ms or less for `/status`, `/api/transfers` and
`/api/address/{address}/transfers`. A local measurement used PostgreSQL 18.6
with 200,000 blocks, 1,000,000 deployments and 1,000,000 transfers. Each endpoint
received 10 requests per second for 30 s, and a block was committed every 5 s.

| Endpoint | p95 without cache | p95 with cache |
|---|---|---|
| `/status` | 62.4 ms | 3.9 ms |
| `/api/transfers?page=1&limit=20` | 39.4 ms | 1.8 ms |
| `/api/address/{address}/transfers?page=1&limit=20` | 28.5 ms | 1.4 ms |

A cache miss costs the same as an uncached read. When more than 5% of the
requests for a key are misses, the p95 is the uncached latency. For example,
with a block every second at the same request rate, the cached p95 was
72.2 ms, 34.2 ms and 21.1 ms.

A second measurement used live F1R3node test networks: node `dev` at `9d4425179`
(includes the #881 uint256 schema), three validators and an observer, heartbeat
check intervals of 1 s and 3 s, and native transfers about six times per second.
The indexer read the observer, and its cache was on. Each endpoint received 10
requests per second for 30 min. The client measured the p95:

| Heartbeat (indexed blocks per minute) | Endpoint | Trace parsed on the event loop | Trace parsed in a worker process |
|---|---|---|---|
| 1 s (37) | `/status` | 562 ms | 8.1 ms |
| 1 s (37) | `/api/transfers?page=1&limit=20` | 491 ms | 5.9 ms |
| 1 s (37) | `/api/address/{address}/transfers?page=1&limit=20` | 490 ms | 6.7 ms |
| 3 s (12) | `/status` | 745 ms | 11.0 ms |
| 3 s (12) | `/api/transfers?page=1&limit=20` | 1154 ms | 10.7 ms |
| 3 s (12) | `/api/address/{address}/transfers?page=1&limit=20` | 1153 ms | 12.6 ms |

The node returns the replay trace of a block as one JSON document: 23 MB for a
block with five transfers. Parsing it took about 0.6 s. While the event loop
parsed a trace, every request waited, also a cache hit. The cache hit ratio was
91–98% in both columns, and turning the cache off did not change the p95 of the
first column. The indexer now parses the trace and extracts its events in a worker
process. The tables held about 20,000 transfers, so this measurement shows the
effect of a live block rate and replay traces; the synthetic measurement above
shows the effect of table size.

This was a 30 min window on test networks, not one week on a deployment. In that
window, the client-side p95 of all three endpoints met the 50 ms target. A low
p95 does not show that the index is current. Check `indexer_sync_lag_blocks`;
see [Block throughput](#block-throughput).

### Block throughput

The indexer reads the replay trace of every block that has deployments. A block
with five native transfers has a trace of about 23 MB. One measurement used a live
F1R3node test network: node `dev` at `9d4425179`, three validators and an observer
(8 CPU, the testbed default of 2 Tokio worker threads), a 1 s heartbeat and native
transfers about six times per second. The chain produced about 70 blocks per
minute. The indexer read the observer, and an API client sent 10 requests per
second to each of `/status`, `/api/transfers` and
`/api/address/{address}/transfers`.

Stage times per block with `BLOCK_PREFETCH=0`, from
`indexer_block_stage_duration_seconds`:

| Stage | Mean |
|---|---|
| `details` | 0.08 s |
| `trace_fetch` | 0.55 s |
| `trace_parse` | 0.68 s |
| `write` | 0.11 s |
| `validators` | 0.003 s |

This `trace_parse` value was measured before the `trace_queue` stage existed. It
has no wait for a worker, because `BLOCK_PREFETCH=0` parses one trace at a time,
but it includes the transfer of the trace to the worker process.

| Setting | Indexed blocks per minute |
|---|---|
| `BLOCK_PREFETCH=0` (one block at a time) | 40 |
| `BLOCK_PREFETCH=2`, `TRACE_WORKERS=2` (defaults) | 60 |

With the defaults, the stage that limits the rate is `trace_fetch`. With one
request at a time, the observer returned a trace in 0.55 s on average. With three
requests at a time, each took 1.6 s, that is, about one trace per second in total.
For the first hour, three indexers with different settings read the same
observer. In that hour, `BLOCK_PREFETCH=4` with `TRACE_WORKERS=3` did not index
more blocks than the defaults. For the last 25 min, the indexer with the defaults
read the observer alone and indexed 59 blocks per minute. So the observer sets
the supported rate: on this observer, about 60 blocks per minute with five
transfers each. At 70 blocks per minute the indexer lag grew by about 5 heights
per minute. A slower chain, or blocks with fewer transfers, stays within this
rate.

During the measurement, 99% of the `indexer_event_loop_lag_seconds` samples were
below 50 ms and none was above 250 ms. The client-side p95 of the three
endpoints was 6–18 ms. A trace worker reached a peak of about 0.6 GB of memory
for a 23 MB trace.

## Development and validation

Use CPython 3.15.2 on Linux, or the Docker targets. With a matching interpreter:

```bash
python3.15 -m venv .venv
. .venv/bin/activate
python -m pip install --require-hashes -r requirements-dev.lock
make protos PYTHON=python
python -W error::DeprecationWarning -m pytest tests/ -m "not integration" --strict-markers
python -m pip check
```

The generated `src/grpc_stubs/` directory is ignored. Regenerate it with the
locked generator after protobuf changes; do not hand-edit generated files.
To run the same unit suite in the test image:

```bash
docker build --target test -t asi-indexer-tests:local .
docker run --rm asi-indexer-tests:local python -W error::DeprecationWarning -m pytest tests/ -m "not integration" --strict-markers
```

Tests marked `integration` require disposable services. Supply
`TEST_DATABASE_URL` with CREATEDB permission, plus `TEST_HASURA_URL` and
`TEST_HASURA_ADMIN_SECRET` for an initialized Hasura test stack. Some tests
create/drop a random database; Hasura tests also write fixtures into the configured
source database. Never point these settings at retained application data.

[Database CI](.github/workflows/database-compatibility.yml) is the reference for
production/test builds, dependency isolation, metadata initialization, the full
suite, SQL amount assertions and metrics-client checks. [Unit CI](.github/workflows/tests.yml)
generates bindings and coverage. A run without external settings can skip integration
tests; inspect skips before claiming full validation. Black, Flake8 and mypy are
available as development tools; repository-wide findings are not currently CI gates.

For diagnostics, start with `docker compose ps`, bounded service logs and the
response bodies from status/readiness. For schema failures, identify the applied
migration and use the migration guide; rerunning migration 000 or deleting a volume
is not a repair. Existing documentation does not establish current performance:
measure the selected node, data set and source revision before sizing a deployment.

## Source map

| Area | Files |
|---|---|
| Node reads and synchronization | [grpc_node_client.py](src/grpc_node_client.py), [block_indexer.py](src/block_indexer.py) |
| Exact amounts and native execution | [amounts.py](src/amounts.py), [transfer_reports.py](src/transfer_reports.py), [native_transfers.py](src/native_transfers.py) |
| ORM, SQL and history repair | [models.py](src/models.py), [database.py](src/database.py), [migrations/](migrations/), [reindex_transfers.py](src/reindex_transfers.py) |
| Service and observability | [main.py](src/main.py), [monitoring.py](src/monitoring.py), [alerts.py](src/alerts.py), [config.py](src/config.py) |
| Contributor instructions | [AGENTS.md](AGENTS.md) |

Protocol/SQL/configuration files and implementation at the selected revision take
precedence over older architecture/API guides. Licensed under [Apache 2.0](LICENSE).
