# Database schema snapshot

This directory is a **read-only snapshot** of the ASI Chain Indexer PostgreSQL
schema through revision 009. The canonical, versioned migrations and the Alembic
CLI remain in [asi-alliance/asi-chain-indexer](https://github.com/asi-alliance/asi-chain-indexer/tree/dev/migrations).

The standalone Indexer validates the objects it uses at startup and refuses to
run against a missing or incompatible schema. It does not create or upgrade the
schema itself.

## Files

| Revision | Purpose |
| --- | --- |
| `000_comprehensive_initial_schema.sql` | Base tables, views, triggers and indexes |
| `001_bigint_amounts.sql` | Exact `NUMERIC(78,0)` dust amounts, token precision columns |
| `002_executed_transfers.sql` | Executed-transfer event identity and uniqueness |
| `003_native_transfer_calls.sql` | Native call/result correlation and the public lifecycle view |
| `004_uint256_phlo_prices.sql` | `uint256` phlo prices |
| `005_network_metrics_empty_range.sql` | Empty-range handling in network metric aggregates |
| `006_native_transfer_lifecycle_plans.sql` | Lifecycle view plans, completion index and alias cleanup |
| `007_transfer_index_names.sql` | Drops duplicate transfer address indexes |
| `008_public_aggregates_search_and_actions.sql` | Public height aggregates, grouped heights, trigram search |
| `009_network_peak_tps.sql` | Per-second deployment rollup and `get_peak_tps()` |

The files are forward-only and must run in filename order. Applying them to an
empty `public` schema produces the same objects as the upstream Alembic chain.

## Fresh database

Docker Compose mounts this directory at `/docker-entrypoint-initdb.d`, so an
empty `postgres18_data` volume is initialized automatically. A plain PostgreSQL
container can use the same mount:

```sh
docker run -d --name asi-indexer-db \
  -e POSTGRES_DB=asichain -e POSTGRES_USER=indexer -e POSTGRES_PASSWORD=indexer_pass \
  -v "$PWD/migrations:/docker-entrypoint-initdb.d:ro" \
  postgres:18.6-alpine
```

Initialization scripts run only when `PGDATA` is empty. Restarting an existing
volume does not replay them.

## Existing or populated database

Use the upstream Alembic commands from an `asi-chain-indexer` checkout:

```sh
python -m src.migrate status
python -m src.migrate adopt --revision 009   # explicitly select the verified level
python -m src.migrate upgrade
```

Adoption validates columns, constraints, indexes, views, triggers, functions and
sequences before recording a revision. Never run a bare `alembic stamp`, and
never replay revisions that a database already contains. Follow the
[upstream migration guide](https://github.com/asi-alliance/asi-chain-indexer/blob/dev/migrations/README.md)
for backups, rehearsal and adoption details.

## Changing the schema

Do not edit these files. Add a reviewed forward migration in
`asi-chain-indexer`, verify it on empty and populated databases, and then refresh
this snapshot together with the Indexer's startup validation and the new
revision number.

Hasura metadata (tracked tables, relationships, permissions) is maintained in
`asi-chain-indexer` as well. This repository ships the schema and the rollup
refresh script, not the GraphQL metadata.
