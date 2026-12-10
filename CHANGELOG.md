# Changelog

All notable changes to the ASI-Chain Indexer project will be documented in this file.

## [Unreleased]

### Added

- **Standalone Rust Indexer** - `rust/indexer` builds an `asi-chain-indexer` binary that reads the observer over gRPC and HTTP and commits the same PostgreSQL schema as the Python service. `docker-compose.rust.yml` selects it for the `indexer` service; Python remains the default. The writer keeps every served DAG sibling, writes each block in one transaction before advancing the durable cursor, resumes a bounded and checkpointed ancestor walk after a restart, records permanently pruned heights in the bounded `block_coverage` ledger, and stops on HTTP 410 instead of committing a block without its replay report. Operate one writer per database: the binary holds a PostgreSQL session advisory lock. A steady-state writer reads one finalized header per cycle and refreshes validator, epoch and consensus records only when the cursor advances or every `MAINTENANCE_INTERVAL` seconds (default 60). The [operator guide](rust/indexer/README.md) covers startup, recovery commands and the [benchmark report](docs/benchmarks/standalone-rust.md).

- **Peak TPS query and per-second rollup** - migration 009 adds the private `network_tps_seconds` table, `refresh_network_tps_seconds()` and the public `get_peak_tps(p_range_hours, p_window_seconds)` / `network_peak_tps_view` GraphQL fields. `get_peak_tps` returns the highest deployment throughput over a sliding window (1-second peak is index-optimized; `p_range_hours = 0` means all retained history). The metrics-cron now refreshes the per-second rollup after the 5-minute metrics buckets. The explorer uses this to show a real 1-second peak next to the bucket-average TPS.
- **Public height aggregates and grouped heights** - migration 008 allows `blocks_aggregate` for the public role and tracks `block_heights_view` with one row per DAG height (`height`, `block_count`, `latest_block_hash`, `latest_timestamp`, `finalized_count`). The private `block_heights` table is maintained by a `blocks` trigger, so a 20-height page uses the primary-key index instead of grouping the full table (0.07 ms instead of 80 ms at 100k blocks).
- **Node-reported block size** - migration 008 adds nullable `blocks.block_size`, read from the existing `LightBlockInfo.blockSize` response without an extra RPC. New and re-indexed blocks carry the serialized size; rows indexed before migration 008 keep `NULL` until they are re-indexed, and readers show `N/A` for them.
- **Prefix and trigram search indexes** - migration 008 adds `pg_trgm` GIN indexes for the public search fields and `varchar_pattern_ops` indexes for exact/prefix lookups, and drops the redundant `idx_blocks_hash` copy of the primary-key index. `API_REFERENCE.md` documents the exact, prefix and substring query shapes and the `(timestamp, id)` cursors.
- **Deployment actions** - `deployments.deployment_action` records exact system-contract actions: `pos_bond`, `pos_withdraw`, `pos_delegate`, `pos_undelegate`, `pos_complete_undelegate`, `pos_claim_rewards`, `vault_transfer`, `registry_lookup`, `registry_insert` and `pos_other`. The classifier masks Rholang comments and ordinary double-quoted strings, requires the `rho:system:pos` / `rho:vault:system` capabilities, and ignores locally bound `PoS`/`SystemVault` channels, so text and local names are not counted as system actions. `scripts/backfill_deployment_actions.py` backfills older rows without reclassifying `genesis_mint` or `genesis_bond`.
- **Public API benchmark helpers** - `scripts/seed_benchmark_data.py` writes disposable blocks, DAG siblings, deployments and transfers; `scripts/benchmark_public_api.py` measures the public GraphQL role. Results and query plans are in `docs/benchmarks/public-api.md`.
- **Historical block-finality reconciliation** - two bounded sweeps recheck stored `unfinalized` hashes with the observer's `isFinalized` RPC: the most recent `FINALITY_RECENT_HEIGHTS` heights (default 64) and older history, newest-first. The sweeps cover stored siblings below the finalized tip and checkpoint the historical scan. Missing hashes have a separate unknown verdict. New metrics `indexer_block_finality_verdicts_total{verdict}` and `indexer_block_finality_promotions_total`, plus `block_finality_status` / `block_finality_history_status` rows exposed under `block_finality` in `/status`. `python -m src.backfill_block_finality` supports a dry-run and explicit height bounds.

- **Height coverage for observer-pruned block bodies** - the range request now sets `include_missing` and reads the `pruned` / `unavailable` split added by [F1R3FLY-io/f1r3node-rust#1097](https://github.com/F1R3FLY-io/f1r3node-rust/pull/1097). A height whose every reported hash is permanently pruned no longer pins the cursor: it is covered, its hashes are recorded in the bounded `indexer_state` row `block_coverage`, and `GET /status` reports them under `coverage`. An `unavailable` body (retry eligible) or an unclassified gap still keeps the cursor below its height. An observer that ignores the field answers exactly as before. A stored block whose ancestry crosses a pruned body is indexed but recorded as degraded, and an unindexed parent outside the requested range is classified once through `GET /api/block/{hash}`: only `410 block_pruned` is permanent, while `503 block_unavailable` and any other answer stay retryable. Such a hash joins the ledger's `classified_hashes` list, because the answer names no height, and the live set of pruned hashes mirrors the bounded ledger instead of growing for the process lifetime. New metrics: `indexer_pruned_block_hashes_total`, `indexer_pruned_degraded_blocks_total` and `indexer_prune_floor_height`.
- `GET /api/address/{address}` returns the spendable balance in base units, token decimals, and the observer's finalized block hash and height. It returns HTTP 503 until the Indexer verifies the node's token precision.
- ✅ **Pending deploys from all validators** — a deploy waits only in the buffer of the validator that received it (deploys are not gossiped, and an observer rejects them), so reading the observer always returned an empty view. `PENDING_DEPLOYS_NODES` (comma-separated `host:port`) lists the validators to read. A task separate from the block sync loop reads them concurrently every `PENDING_DEPLOYS_INTERVAL` (default 1 s, before: once per sync cycle after block indexing) with `PENDING_DEPLOYS_TIMEOUT` (default 0.5 s), merges the buffers by signature, expires an unreachable validator’s snapshot on the first refresh at least 30 s after its last successful read and writes `pending_deploys` only when the merged set changes. `fetched_at` is now the time the indexer first saw a deploy. New `indexer_state` row `pending_deploys_status` (`nodes`, `reachable`, `count`, `total_available`, `interval_ms`) is rewritten on change and at least every 10 s. New metrics: `indexer_pending_deploys`, `indexer_pending_deploy_nodes_configured`, `indexer_pending_deploy_nodes_reachable`, `indexer_pending_deploy_refresh_failures_total` and `indexer_pending_deploy_refresh_duration_seconds`.
- ✅ **Block stage timings and event-loop lag (#55, #56)** — `indexer_block_stage_duration_seconds{stage}` records the `details`, `trace_fetch`, `trace_queue`, `trace_parse`, `write` and `validators` stages of each block. `trace_queue` is the wait for a free trace worker; `trace_parse` is timed inside the worker. `indexer_sync_duration_seconds` and `indexer_node_request_duration_seconds{request}` were declared but stayed empty; they now record each batch and each node request of the sync loop. `indexer_event_loop_lag_seconds` records how late a task that sleeps 0.1 s wakes up, so a stall of the event loop is visible without a client-side load generator.
- ✅ **Read cache for `/status` counts and transfer lists (#31)** — an in-process read-through cache serves the `blocks`, `deployments` and `transfers` counts of `/status`, `/api/transfers` and `/api/address/{address}/transfers`. Every processed block (also a backfill below the cursor) and every detected reorg drops all entries; a read that overlaps a commit is not stored. `READ_CACHE_ENABLED` (default `true`) and `READ_CACHE_MAX_ENTRIES` (default 256) control it, and a cache failure falls back to a direct query. New metrics: `indexer_read_cache_{hits,misses,evictions,errors}_total`, `indexer_read_cache_entries`, `indexer_read_cache_enabled`. At 1,000,000 transfers with a block every 5 s, the p95 of `/status` fell from 62.4 ms to 3.9 ms. No Redis: the cache is per process.
- ✅ **Per-endpoint read latency (#31)** — `indexer_http_request_duration_seconds{endpoint,method,status}` records the serving time of every monitoring and API request. `endpoint` is the route template (for example `/api/address/{address}/transfers`), so raw paths and unknown routes cannot create new series. This is the measurement step before any read cache.
- ✅ **Public `native_transfer_lifecycle` GraphQL view** — `full-init-hasura.sh` tracks the read-only view with public select (no aggregations) and its relationships (`initiation_deployment`, `completion_deployment`, `initiation_block`, `completion_block`, `transfer`, `deployments.native_transfer_calls`, `deployments.completed_native_transfers`). The raw call, result and alias tables stay untracked. Previously only the unsupported `configure-hasura.py` exposed the view.
- ✅ **Lifecycle lookups by deploy use indexes** — tracked migration 006 adds an index on `native_transfer_results(deploy_id)` and links results and aliases to calls with `UNION ALL`. A lookup by `initiation_deploy_id` or `completion_deploy_id` no longer reads every native transfer result (about 1 s → under 1 ms on 450,000 results).

### Changed
- **Metrics cron also refreshes peak TPS** — `refresh-network-metrics-once.sh` calls `refresh_network_tps_seconds()` after `refresh_network_metrics_buckets()` in a separate `psql` call, so a peak-TPS failure cannot roll back the metric buckets. `TPS_LOOKBACK_HOURS` (default 720) controls the first backfill, and `TPS_REBUILD_MINUTES` (default 10) recomputes a short tail so late-indexed deploys and reorg removals are reflected. `refresh_network_tps_seconds(0, 10)` rebuilds all retained history and repeats that rebuild on every call; run it once, then keep `TPS_LOOKBACK_HOURS` bounded. Upgrades must apply migration 009 and re-run `scripts/full-init-hasura.sh` to track the new function/view.
- ⚠️ **Pending deploys are off unless `PENDING_DEPLOYS_NODES` is set** — `ENABLE_PENDING_DEPLOYS_SYNC` is removed and ignored. With an empty list the indexer does not read any buffer and, at startup, deletes the `pending_deploys` rows and the `pending_deploys_status` / `pending_deploys_total_available` state, so explorers can hide the view instead of showing an empty or stale queue.
- Default to the `uint256` wire profile and 18 native-token decimals in Python, Compose and the ASI environment templates. Legacy operators must set `NODE_PROTOCOL_PROFILE=classic` before rebuilding and at runtime, and `NATIVE_TOKEN_DECIMALS=8` for eight-decimal chains. Rebuild/regenerate bindings when changing profiles; existing amounts and recorded precision are not rescaled. `deploy.sh` keeps these defaults and validates settings and Compose configuration before container changes, including `--clean`, without printing environment secrets.
- 🔄 **`/metrics` and `/status` no longer call the node (#31)** — the sync loop records the last finalized height it read, and both endpoints use that value. Before, every scrape and every status request made its own `getLastFinalizedBlock` RPC in addition to the sync loop. `/status` adds `node.latest_block_observed_at` (UTC with `+00:00`); `node.connected` now reports whether the last sync-loop read succeeded. New gauges `indexer_node_reachable`, `indexer_chain_tip_height` and `indexer_chain_tip_observed_timestamp_seconds` show the validity and age of the observation; without a valid observation `indexer_sync_lag_blocks` is NaN instead of a stale zero. `/readiness` still checks the node on every probe.
- Add explicit Alembic status/upgrade/adopt commands around existing SQL migrations, with revision tracking, schema validation, transactional rollback and concurrent-run protection.
- Upgrade the supported Docker and CI interpreter from Python 3.14.10 to 3.15.2 after clean-image and PostgreSQL/Hasura compatibility validation. Unit CI keeps the `uint256` profile on 3.14.10 as a separate transitional job, so both interpreters are exercised, and names its reports by interpreter version. CI now also asserts the native `_decimal` module in the production image and fails when `Dockerfile`, `DEPENDENCIES.md` or `README.md` does not name the interpreter it runs on. The builder stage no longer installs `gcc`, `python3-dev` or `libpq-dev`, because every locked distribution installs from a wheel.
- Upgrade the Docker/CI baseline to Python 3.13.18, lock transitive Python dependencies with hashes, and separate production packages from test/development tools.
- Refresh pytest, pytest-asyncio, coverage, Black, Flake8 and mypy; remove unused aiofiles typing stubs.

- 🔄 **grpcio 1.83.0 → 1.85.1, grpcio-tools 1.83.0 → 1.85.1, protobuf 7.35.1 → 7.36.2** — the generator and the runtime move together because the generated `*_pb2.py` modules carry a gencode version the runtime must satisfy. `protos/` is unchanged, so the wire contract with the node is identical; only the generated stubs are new. Stubs are regenerated by the Docker build and `make protos`.
- 🔄 **aiohttp 3.9.5 → 3.14.5** — picks up the DoS/CVE fixes accumulated since the 3.9 line and current CPython wheels. Used by the monitoring server and the Mattermost alert client; no API changes were required.
- 🔄 **asyncpg 0.29.0 → 0.32.0** — PostgreSQL 18 compatibility fixes and current CPython wheels, consistent with the 18.6 Compose baseline.
- 🔄 **python-dotenv 1.0.1 → 1.2.4** — required as a floor by the `pydantic-settings` 2.16 upgrade.
- 🔄 **pydantic 2.7.4 → 2.14.3, pydantic-settings 2.3.4 → 2.16.2** — current 2.x line. `Settings` now declares `model_config = SettingsConfigDict(...)` instead of the class-based `Config`, which removes the `PydanticDeprecatedSince20` warning; environment handling (case-insensitive lookup, `.env` loading, extra keys, hidden inputs in errors) is unchanged.
- 🔄 **sqlalchemy 2.0.31 → 2.1.8** — pinned with the `[asyncio]` extra because 2.1 no longer pulls `greenlet` in as a default dependency while `src/database.py` uses the asyncio extension. `declarative_base` is imported from `sqlalchemy.orm`, as `sqlalchemy.ext.declarative` is deprecated.
- 🔄 **structlog 24.2.0 → 26.1.0, prometheus-client 0.20.0 → 0.26.0, click 8.1.7 → 8.5.1** — logging, metrics and CLI libraries brought to their current releases; no API changes were required.
- 🔄 **pycryptodome 3.20.0 → 4.4.0** — the only use is `Crypto.Hash.keccak` in `src/addr.py`, covered by the address derivation tests.
- **Observer retention requirements** — the README now states how a complete history is obtained from a node that deletes finalized block bodies: an archive observer (`casper.enable-block-store-gc = false`, with history pruning off when replay-derived transfers matter) or an indexer started at genesis and kept inside the node's retention window (335 heights with the shipped defaults, swept every 5 minutes). It also explains why an observer restored above genesis pins the cursor until `START_FROM_BLOCK` matches its earliest known height, and that the default `LAG_ALERT_BLOCKS` of 500 is deeper than that window. Fresh starts now probe for missing history. Operators can monitor observer identity changes, the live retention margin and historical replay refusals. [Issue #72](https://github.com/asi-alliance/asi-chain-indexer/issues/72).

### Removed
- ❌ **`tenacity`, `aiohttp-cors`** — unused runtime pins; retries live in `src/resilience.py`. Alembic 1.20.1 is now used by the explicit migration commands.
- ❌ **`src/cache.py`** — dead Redis module: nothing imported it, `redis` was never in `requirements.txt`, and `settings.redis_url` never existed. Remove it rather than add an unused dependency.

### Fixed
- ✅ **Late block finalization updates grouped heights** — when the observer later reports a known block as finalized, re-indexing it refreshes `blocks.finalization_status` (and a missing block size) instead of returning early. The `blocks` trigger then updates `block_heights.finalized_count`, so the public `block_heights_view` and `blocks_aggregate` do not keep a stale count. A regression test indexes an unfinalized sibling, re-indexes it as finalized and checks the view.
- ✅ **Block throughput (#55)** — while the indexer writes a block, it reads the details and replay traces of up to `BLOCK_PREFETCH` later blocks of the batch (default 2). `TRACE_WORKERS` worker processes (default 2) parse the traces, and the lowest waiting height gets the next free worker; amount formatting keeps its own worker. Blocks are still written one at a time, in height order. On a live test network with a 1 s heartbeat and five transfers per block, the indexer indexed 60 blocks per minute instead of 40. The observer's trace responses then limited the rate: about one 23 MB trace per second. `BLOCK_PREFETCH=0` restores the previous order.
- ✅ **Requests no longer wait for replay trace parsing (#52)** — the indexer parsed the replay trace of each block (`/reporting/trace`, 23 MB for a block with five transfers, about 0.6 s) on the event loop, so every API and monitoring request waited behind it, also a cache hit. Parsing and event extraction now run in a worker process. On a live test network with a heartbeat of 1 s, the client-side p95 of `/status`, `/api/transfers` and `/api/address/{address}/transfers` fell from 490–562 ms to 6–8 ms. `indexer_http_request_duration_seconds` starts when the handler runs and does not show this wait.
- ✅ **Duplicate transfer address indexes (#31)** — tracked migration 007 drops `idx_transfers_from_address` and `idx_transfers_to_address`, exact copies of `idx_transfers_from` and `idx_transfers_to` that migration 000 also created. Each transfer insert no longer maintains two copies. `src/models.py` now declares the same `transfers` index names and definitions as the migrations. Adoption rejects a database that still has an index that the selected revision drops, so a 006 database cannot be adopted as 007.
- ✅ **Hasura startup on hosts with many CPUs (#42)** — Compose sets `GHCRTS=-maxN8` (override with `HASURA_GHCRTS`). The image default `-N` started one GHC capability per CPU; on a 384-CPU host Hasura opened 1548 file descriptors against the 1024 soft limit and exited with a `TimerManager` error.
- ✅ **`get_network_metrics` on an empty database (#41)** — tracked migration 005 replaces the function with the same signature. Without blocks, deployments and transfers it returns `p_divisions` empty buckets that end at `now()` instead of failing with `interval out of range`.

## [2.3.0] - 2026-09-08

### 🚀 Pending Deploys Tracking

This release integrates the node's new `getPendingDeploys` gRPC RPC, giving the explorer visibility into deploys sitting in the node's deploy buffers before they are included in a block.

### Added
- ✅ **`pending_deploys` table** — ephemeral snapshot of the node's deploy buffers (`deploy_storage` + rejected-recovery buffer), fully refreshed (DELETE + INSERT) every sync cycle (`SYNC_INTERVAL`, default 5s). Intentionally no `block_hash`/FK — these deploys are not yet in any block; once included, they appear in `deployments` with the same `sig`/`deploy_id`.
- ✅ **`getPendingDeploys` RPC** vendored into `protos/` (`PendingDeploysQuery`, `PendingDeployInfo`, `PendingDeploysResponsePayload`, `PendingDeploysResponse`) and exposed via `GrpcNodeClient.get_pending_deploys()` with optional deployer filter. Raw bytes fields (`deployer`, `sig`) are hex-encoded for consistency with the `deployments` table.
- ✅ **`is_rejected` provenance flag** — distinguishes fresh deploys (`deploy_storage`) from those recovering after a merge conflict (rejected-recovery buffer).
- ✅ **Truncation detection** — the node caps the response at 1000 entries; the pre-cap `totalAvailable` count is persisted in `indexer_state` under key `pending_deploys_total_available`.
- ✅ **Hasura exposure** — `pending_deploys` tracked with public SELECT (`limit: 5000`), aggregations enabled (count badge), plus manual relationships `deployer_validator` (→ validators) and `included_deployment` (→ deployments, non-null once included).
- ✅ **`ENABLE_PENDING_DEPLOYS_SYNC` feature flag** (default `true`) — controls the polling task; on node failure the last snapshot is preserved instead of wiped.

### Changed
- 🔄 **`indexer_state`** is now actively used at runtime (previously only initial migration rows) — holds `pending_deploys_total_available` per sync cycle.

### Technical Details
- **Graceful degradation**: if the node does not implement `getPendingDeploys` yet (older node version), the sync task logs the RPC error and keeps the last snapshot — no crash, no wipe.
- **Migration**: schema lives in the single comprehensive migration (`000_comprehensive_initial_schema.sql`); existing databases get the new table automatically via SQLAlchemy `create_all` at indexer startup.

### [2.1.2]  Changed - 2025-10-27
- 🔄 **ASI address validation** updated from `range(53, 57)` to `range(52, 57)`
- Rename REV to ASI

## [2.1.1] - 2025-09-09

### 🔧 Data Quality & Bond Detection Fixes

This patch release fixes critical issues with validator bond detection and data quality, ensuring accurate blockchain data indexing.

### Fixed
- ✅ **Validator bond detection** - Updated regex pattern to handle new CLI output format with abbreviated keys
- ✅ **Data quality** - Empty deployment error messages now properly converted to NULL (prevents false error counts)
- ✅ **Hasura relationships** - Automatic configuration now completes before user prompts in deploy.sh

### Technical Details
- **Bond Detection Fix**: CLI output changed from `Validator: <key> | Stake: <amount>` to `1. 04837a4c...b2df065f (stake: 1000)`
- **Error Message Handling**: Empty strings ("") in error_message field now stored as NULL
- **Deployment Script**: Relationship setup moved earlier in deploy.sh for better reliability

### Stats After Fix
- **Validator bonds**: Now correctly showing 3 bonded validators (was 0)
- **Deployment errors**: Accurate error count (no more false positives from empty strings)
- **GraphQL relationships**: All nested queries working immediately after deployment

## [2.1.0] - 2025-08-06

### 🚀 Enhanced ASI Transfer Detection

This release improves upon v2.0 with enhanced transfer detection capabilities, supporting both variable-based and match-based Rholang patterns. The indexer now detects previously missed transfers in blocks like 365 and 377.

### Added
- ✅ **Match-based transfer pattern detection** - `match ("addr1", "addr2", amount)` pattern support
- ✅ **Enhanced address validation** - Now accepts 53-56 character ASI addresses (previously 54-56)
- ✅ **Bash-based Hasura configuration** - Zero Python dependencies for GraphQL setup
- ✅ **Transfer analysis script** - `analyze_transfers.py` for comprehensive transfer reports
- ✅ **Improved deployment script** - Pre-pulls Docker images with retry logic

### Changed
- 🔄 **REV address validation** updated from `range(54, 57)` to `range(53, 57)`
- 🔄 **Transfer extraction logic** enhanced with `DIRECT_TRANSFER_PATTERN` regex
- 🔄 **Hasura configuration** now prefers bash script over Python
- 🔄 **Documentation** updated across all MD files to reflect v2.1 improvements

### Fixed
- ✅ **Missing transfers in blocks 365 and 377** - Now properly detected
- ✅ **53-character REV addresses** - Previously rejected, now accepted
- ✅ **Python dependency issues** - Hasura config no longer requires requests module

### Transfer Detection Stats
- **Genesis transfers**: 4 validator bonds (2,000,000 REV total)
- **User transfers detected**: 3 transfers (97,553 REV total)
  - Block 334: 88,888 REV
  - Block 365: 7,777 REV (newly detected)
  - Block 377: 888 REV (newly detected)

## [2.0.0] - 2025-08-06

### 🚀 Major Update: Network-Agnostic Genesis Support

This release represents a revolutionary upgrade with network-agnostic genesis processing, enabling automatic extraction of validator bonds and REV allocations from any ASI-Chain network. The indexer now processes the entire blockchain from block 0 without limitations.

### Added
- ✅ **Network-agnostic genesis processing** - Automatic validator bond extraction
- ✅ **Balance state tracking** - Separate bonded/unbonded balances per address
- ✅ **Variable-based REV transfer detection** - Modern Rholang pattern matching
- ✅ **GraphQL API via Hasura** - Automatic configuration with deploy.sh
- ✅ **One-command deployment** - deploy.sh handles everything automatically
- ✅ **Rust CLI client integration** - Complete wrapper for 9 CLI commands
- ✅ **Full blockchain sync from genesis** - No more 50-block API limitation
- ✅ **Enhanced data extraction capabilities:**
  - Genesis validator bonds and REV allocations
  - Balance states with bonded/unbonded separation
  - Variable-based transfer patterns (@fromAddr, @toAddr)
  - Block justifications as JSONB
  - Fault tolerance metrics
  - Pre-state and state root hashes
  - Epoch transitions tracking
  - Network consensus monitoring
  - Validator quarantine status
- ✅ **10 comprehensive database tables:**
  - `balance_states` - Address balance tracking
  - `epoch_transitions` - Track epoch changes and timing
  - `network_stats` - Network health and participation metrics
  - `block_validators` - Block signers/justifications
  - Plus enhanced existing tables
- ✅ **New API endpoints:**
  - `/api/balance/{address}` - Get bonded/unbonded balances
  - `/api/epochs` - Epoch transition information
  - `/api/consensus` - Network consensus status
- ✅ **Enhanced monitoring metrics:**
  - Genesis bonds extracted count
  - Balance states updated
  - CLI command execution counts
  - CLI error tracking
  - Network health score (0-1)
  - Epoch transition events

### Changed
- 🔄 **Complete indexer rewrite** (`rust_indexer.py`) using CLI commands
- 🔄 **Batch size** set to 50 blocks
- 🔄 **Start from block 0** by default (configurable)
- 🔄 **Enhanced block processing** with parallel CLI command execution
- 🔄 **Improved error handling** with CLI-specific retry logic
- 🔄 **Docker deployment** simplified with pre-compiled binary

### Fixed
- ✅ **Historical sync limitation** - Can now sync entire blockchain
- ✅ **Foreign key constraints** - Removed problematic validator constraint
- ✅ **Column size limitations** - Increased to 150 chars for addresses
- ✅ **Schema migration ordering** - Fixed dependency issues
- ✅ **Genesis bond extraction** - Now works for any network
- ✅ **REV transfer patterns** - Supports variable-based Rholang

### Technical Details
- **Cross-compilation**: macOS ARM64 → Linux x86_64 using musl
- **CLI Commands Used**: 
  - `last-finalized-block`, `get-blocks-by-height`, `blocks`
  - `get-deploy`, `bonds`, `active-validators`
  - `epoch-info`, `network-consensus`, `show-main-chain`
- **Database Changes**:
  - Added `balance_states` table for address balance tracking
  - Added `state_root_hash`, `bonds_map`, `finalization_status` to blocks
  - Added `deployment_type` to deployments
  - Increased address columns to VARCHAR(150) for validator keys
  - Dropped `validator_bonds_validator_public_key_fkey` constraint
  - Added JSONB fields for bonds_map and justifications

### Migration Guide
1. Stop existing indexer: `docker compose down`
2. Backup data (optional): `docker exec asi-indexer-db pg_dump -U indexer asichain > backup.sql`
3. Run deployment script: `./deploy.sh`
4. Script will:
   - Build and start all services
   - Configure Hasura GraphQL automatically
   - Process genesis block with validator bonds
   - Begin syncing from block 0

### Performance
- Syncs 50 blocks in ~1 second
- Full chain sync capability (no limitations)
- CLI command latency: 10-50ms
- Memory usage: ~80MB (indexer) + ~50MB (database)

## [1.2.0] - 2025-08-05

### Added
- ✅ Automatic deployment error detection - sets `errored=true` when error_message exists
- ✅ Database cleanup script for historical data consistency
- ✅ Enhanced error tracking logic in deployment processing

### Changed
- ✅ Updated deployment processing to check both errored flag and error_message
- ✅ Improved error status consistency across the system

### Fixed
- ✅ Fixed 2,413 historical deployments showing as successful when they had error messages
- ✅ Resolved deployment status display issues in explorer
- ✅ Corrected "Insufficient funds" deployments showing incorrect status

### Database Updates
```sql
-- Applied to fix historical data
UPDATE deployments 
SET errored = true 
WHERE errored = false 
AND error_message IS NOT NULL 
AND length(error_message) > 0;
```

## [1.1.0] - 2025-08-05

### Added
- ✅ Enhanced block metadata extraction (parent hash, state root, finalization status)
- ✅ Added JSONB bonds mapping storage for complex validator queries
- ✅ Implemented smart contract type classification (6 categories)
- ✅ Added partial hash search for blocks and deployments with optimized indexes
- ✅ Created network statistics endpoint with real-time analytics
- ✅ Added address transaction history lookup capability
- ✅ Implemented block-validator relationship tracking via justifications
- ✅ Enhanced all API endpoints with new data fields and search capabilities
- ✅ Added comprehensive database views for performance optimization

### Changed
- ✅ Removed hardcoded validator names - now uses public keys directly
- ✅ Updated all documentation to reflect v1.1 features

### Fixed
- ✅ Resolved Decimal JSON serialization errors in transfer endpoints
- ✅ Fixed Docker container caching issues preventing code updates
- ✅ Corrected validator name field length constraints

### Database Schema Changes
- Added `parent_hash`, `state_root_hash`, `finalization_status`, `bonds_map` to blocks table
- Added `deployment_type` to deployments table
- Added `block_validators` table for validator-block relationships
- Extended validator `name` field to VARCHAR(160) to accommodate public keys

## [1.0.0] - 2025-08-05

### Added
- Initial release of ASI-Chain Indexer
- Real-time block synchronization from RChain nodes
- PostgreSQL storage with optimized indexes
- REV transfer extraction from Rholang deployments
- Validator tracking and bond management
- Complete REST API for data access:
  - `/health` - Basic health check
  - `/ready` - Database and node connectivity check
  - `/status` - Detailed indexer status
  - `/metrics` - Prometheus metrics endpoint
  - `/api/blocks` - List blocks with pagination
  - `/api/blocks/{number}` - Get specific block with details
  - `/api/deployments` - List deployments with filtering
  - `/api/deployments/{id}` - Get specific deployment
  - `/api/transfers` - List REV transfers with filtering
  - `/api/validators` - List all validators
- Docker deployment with automatic database setup
- Asynchronous HTTP client with retry logic
- Configurable sync intervals and batch sizes
- Database migrations for schema management
- Comprehensive test suite

### Performance
- Memory usage: ~60MB (indexer) + ~30MB (database)
- CPU usage: <0.1% during normal operation
- API response time: <10ms for all endpoints
- Processes up to 50 blocks per batch

### Known Limitations
- RChain API only returns most recent ~50 blocks
- Cannot access historical blocks beyond the API window
- Must maintain continuous operation for complete history

### Fixed
- Database field lengths for validator public keys (VARCHAR(160))
- Metrics endpoint charset issue in content_type
- SQL query placeholders for asyncpg compatibility ($1 style)
- JSON serialization for datetime objects
- Block data extraction from nested API response structure

### Security
- Read-only access to RChain node
- No private key handling
- Parameterized SQL queries
- Input validation on all API endpoints

## Future Releases

### Planned Features
- WebSocket support for real-time notifications
- Enhanced REV transfer pattern detection
- Historical block import functionality
- Enhanced analytics and reporting
- Multi-node support for redundancy
- Shard support for multi-shard networks
