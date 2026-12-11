#!/bin/sh
set -e

LOOKBACK_HOURS="${LOOKBACK_HOURS:-168}"
BUCKET_SECONDS="${BUCKET_SECONDS:-300}"
TPS_LOOKBACK_HOURS="${TPS_LOOKBACK_HOURS:-720}"
TPS_REBUILD_MINUTES="${TPS_REBUILD_MINUTES:-10}"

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
  DB_URL="$DATABASE_URL"
fi

now() {
  date -u +"%Y-%m-%dT%H:%M:%S%z"
}

if [ -z "$DB_URL" ]; then
  echo "[metrics-cron] $(now) ❌ DB URL is not set (neither --db_url nor \$DATABASE_URL)"
  exit 1
fi

echo "[metrics-cron] $(now) Running refresh_network_metrics_buckets(LOOKBACK=${LOOKBACK_HOURS}, BUCKET=${BUCKET_SECONDS}) and refresh_network_tps_seconds(LOOKBACK=${TPS_LOOKBACK_HOURS}, REBUILD=${TPS_REBUILD_MINUTES}m)..."

# Separate calls keep the two rollups independent. A missing peak-TPS rollup or a
# slow peak-TPS backfill must not roll back the 5-minute metric buckets.
if psql "$DB_URL" -v ON_ERROR_STOP=1 -c \
  "SELECT public.refresh_network_metrics_buckets(${LOOKBACK_HOURS}, ${BUCKET_SECONDS});"; then
  echo "[metrics-cron] $(now) ✅ refresh_network_metrics_buckets finished successfully"
else
  echo "[metrics-cron] $(now) ⚠️ refresh_network_metrics_buckets failed"
fi

if psql "$DB_URL" -v ON_ERROR_STOP=1 -c \
  "SELECT public.refresh_network_tps_seconds(${TPS_LOOKBACK_HOURS}, ${TPS_REBUILD_MINUTES});"; then
  echo "[metrics-cron] $(now) ✅ refresh_network_tps_seconds finished successfully"
else
  echo "[metrics-cron] $(now) ⚠️ refresh_network_tps_seconds failed"
fi
