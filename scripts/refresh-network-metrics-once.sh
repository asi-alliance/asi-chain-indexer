#!/bin/sh
set -eu

LOOKBACK_HOURS="${LOOKBACK_HOURS:-720}"
BUCKET_SECONDS="${BUCKET_SECONDS:-300}"
TPS_LOOKBACK_HOURS="${TPS_LOOKBACK_HOURS:-720}"
TPS_REBUILD_MINUTES="${TPS_REBUILD_MINUTES:-10}"
STATEMENT_TIMEOUT_MS="${STATEMENT_TIMEOUT_MS:-120000}"

DB_URL=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --db_url)
      DB_URL="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done

# fallback to env (for metrics-cron container)
if [ -z "$DB_URL" ]; then
  DB_URL="${DATABASE_URL:-}"
fi

now() {
  date -u +"%Y-%m-%dT%H:%M:%S%z"
}

if [ -z "$DB_URL" ]; then
  echo "[metrics-cron] $(now) ❌ DB URL is not set (neither --db_url nor \$DATABASE_URL)"
  exit 1
fi

# psql does not understand the SQLAlchemy driver suffix accepted by the service.
DB_URL=$(printf '%s' "$DB_URL" | sed 's#^postgresql+asyncpg://#postgresql://#')

# A hung refresh must not let the next cron tick start another one. The SQL
# function also takes an advisory lock; this covers the whole script, including
# the peak-TPS call.
LOCK_DIR="${TMPDIR:-/tmp}/asi-indexer-metrics-refresh.lock"
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
  echo "[metrics-cron] $(now) ⚠️ another refresh is running; skipping"
  exit 0
fi
trap 'rmdir "$LOCK_DIR" 2>/dev/null || true' EXIT INT TERM

export PGCONNECT_TIMEOUT="${PGCONNECT_TIMEOUT:-5}"
export PGOPTIONS="-c statement_timeout=${STATEMENT_TIMEOUT_MS}"

echo "[metrics-cron] $(now) Running refresh_network_metrics_buckets(LOOKBACK=${LOOKBACK_HOURS}, BUCKET=${BUCKET_SECONDS}) and refresh_network_tps_seconds(LOOKBACK=${TPS_LOOKBACK_HOURS}, REBUILD=${TPS_REBUILD_MINUTES}m)..."

status=0

# Separate calls keep the rollups independent. A missing peak-TPS rollup or a
# slow peak-TPS backfill must not roll back the 5-minute metric buckets.
if psql -X "$DB_URL" -v ON_ERROR_STOP=1 -c \
  "SELECT public.refresh_network_metrics_buckets(${LOOKBACK_HOURS}, ${BUCKET_SECONDS});"; then
  echo "[metrics-cron] $(now) ✅ refresh_network_metrics_buckets finished successfully"
else
  echo "[metrics-cron] $(now) ⚠️ refresh_network_metrics_buckets failed"
  status=1
fi

if psql -X "$DB_URL" -v ON_ERROR_STOP=1 -c \
  "SELECT public.refresh_network_tps_seconds(${TPS_LOOKBACK_HOURS}, ${TPS_REBUILD_MINUTES});"; then
  echo "[metrics-cron] $(now) ✅ refresh_network_tps_seconds finished successfully"
else
  echo "[metrics-cron] $(now) ⚠️ refresh_network_tps_seconds failed"
  status=1
fi

# One statement gives every tab the same snapshot. Count transfer events
# separately since one deploy can have many. Match Hasura's _neq on NULL.
if psql -X "$DB_URL" -v ON_ERROR_STOP=1 <<'SQL'
INSERT INTO public.indexer_state AS current_counts (key, value, updated_at)
SELECT 'transaction_counts_v1',
       jsonb_build_object(
           'as_of_ms', floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint,
           'deployments', (SELECT count(*) FROM public.deployments),
           'contracts', (SELECT count(*) FROM public.deployments
                         WHERE deployment_type = 'smart_contract'),
           'other', (SELECT count(*) FROM public.deployments d
                     WHERE d.deployment_type <> 'smart_contract'
                       AND NOT EXISTS (SELECT FROM public.transfers t WHERE t.deploy_id = d.deploy_id)),
           'transfers', (SELECT count(*) FROM public.transfers)
       )::text,
       statement_timestamp() AT TIME ZONE 'UTC'
ON CONFLICT (key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
WHERE current_counts.updated_at <= excluded.updated_at;
SQL
then
  echo "[metrics-cron] $(now) transaction_counts_v1 refreshed"
else
  echo "[metrics-cron] $(now) transaction_counts_v1 refresh failed"
  status=1
fi

exit "$status"
