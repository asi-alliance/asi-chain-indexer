#!/bin/sh
set -eu

# Safely rebuild existing network_metrics_buckets rows from raw tables.
# Without --apply this performs a read-only dry run and rolls back.

LOOKBACK_HOURS="${LOOKBACK_HOURS:-720}"
BUCKET_SECONDS="${BUCKET_SECONDS:-300}"
APPLY="false"
DB_URL="${DATABASE_URL:-}"

usage() {
    cat <<'EOF'
Usage: rebuild-network-metrics-buckets.sh [options]

Options:
  --db_url URL            PostgreSQL URL (default: DATABASE_URL)
  --lookback_hours N      Hours before the newest bucket (default: 720)
  --bucket_seconds N      Expected existing bucket width (default: 300)
  --apply                 Commit the rebuild (default: dry run)
  --help                  Show this help
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --db_url)
            DB_URL="$2"
            shift 2
            ;;
        --lookback_hours)
            LOOKBACK_HOURS="$2"
            shift 2
            ;;
        --bucket_seconds)
            BUCKET_SECONDS="$2"
            shift 2
            ;;
        --apply)
            APPLY="true"
            shift
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [ -z "$DB_URL" ]; then
    echo "DB URL is not set (use --db_url or DATABASE_URL)" >&2
    exit 2
fi

DB_URL=$(printf '%s' "$DB_URL" | sed 's#^postgresql+asyncpg://#postgresql://#')

if ! command -v psql >/dev/null 2>&1; then
    echo "psql is required" >&2
    exit 1
fi

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

exec psql -X -d "$DB_URL" -v ON_ERROR_STOP=1 \
    -v lookback_hours="$LOOKBACK_HOURS" \
    -v bucket_seconds="$BUCKET_SECONDS" \
    -v apply="$APPLY" \
    -f "$SCRIPT_DIR/rebuild-network-metrics-buckets.sql"
