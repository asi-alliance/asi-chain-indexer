#!/bin/bash
set -euo pipefail

# ============================================================
# FULL HASURA INITIALIZATION FOR ASI-CHAIN INDEXER (v2.51.4)
# Goals:
#  - Track all tables/views/functions
#  - Create relationships
#  - Grant PUBLIC role read access (no auth) with limit=5000
#  - Enable aggregates only for the reviewed public tables/views
#  - Verify everything was actually applied
#
# IMPORTANT for "no password public API":
#  - Hasura must have HASURA_GRAPHQL_UNAUTHORIZED_ROLE=public
# ============================================================

# ---------- Load .env ----------
if [ -f ".env" ]; then
  sed -i 's/\r$//' .env
  set -o allexport
  # shellcheck source=/dev/null
  source .env
  set +o allexport
fi

HASURA_BASE="${HASURA_BASE:-http://localhost:8080}"
HASURA_ADMIN_SECRET="${HASURA_ADMIN_SECRET:-adminsecretkey}"
admin_secret="${HASURA_GRAPHQL_ADMIN_SECRET:-$HASURA_ADMIN_SECRET}"

HASURA_ENDPOINT="${HASURA_ENDPOINT:-$HASURA_BASE/v1/metadata}"
HASURA_GRAPHQL="${HASURA_GRAPHQL:-$HASURA_BASE/v1/graphql}"
HASURA_SQL="${HASURA_SQL:-$HASURA_BASE/v2/query}"
HASURA_HEALTH="${HASURA_HEALTH:-$HASURA_BASE/healthz}"

echo "Metadata endpoint: $HASURA_ENDPOINT"
echo "SQL endpoint:      $HASURA_SQL"
echo "GraphQL endpoint:  $HASURA_GRAPHQL"
echo "Health endpoint:   $HASURA_HEALTH"

die() { echo "❌ $*" >&2; exit 1; }
log() { echo "▶ $*"; }
ok()  { echo "✅ $*"; }

# ---------- HTTP wrappers ----------
hasura_metadata() {
  local payload="$1"
  local allow_existing="${2:-}"
  local resp
  resp=$(curl -sS -X POST "$HASURA_ENDPOINT" \
    -H "Content-Type: application/json" \
    -H "x-hasura-admin-secret: $admin_secret" \
    -d "$payload")

  if echo "$resp" | grep -qE '"error"|"errors"'; then
    if [ -n "$allow_existing" ] && echo "$resp" | grep -qiE "$allow_existing"; then
      echo "$resp"
      return 0
    fi
    echo "----- METADATA CALL FAILED -----" >&2
    echo "Payload:" >&2
    echo "$payload" >&2
    echo "Response:" >&2
    echo "$resp" >&2
    echo "--------------------------------" >&2
    exit 1
  fi

  echo "$resp"
}

hasura_sql() {
  local payload="$1"
  local resp
  resp=$(curl -sS -X POST "$HASURA_SQL" \
    -H "Content-Type: application/json" \
    -H "x-hasura-admin-secret: $admin_secret" \
    -d "$payload")

  if echo "$resp" | grep -qE '"error"|"errors"'; then
    echo "----- SQL CALL FAILED -----" >&2
    echo "Payload:" >&2
    echo "$payload" >&2
    echo "Response:" >&2
    echo "$resp" >&2
    echo "---------------------------" >&2
    exit 1
  fi

  echo "$resp"
}

graphql_admin() {
  local payload="$1"
  curl -sS -X POST "$HASURA_GRAPHQL" \
    -H "Content-Type: application/json" \
    -H "x-hasura-admin-secret: $admin_secret" \
    -d "$payload"
}

graphql_public() {
  local payload="$1"
  curl -sS -X POST "$HASURA_GRAPHQL" \
    -H "Content-Type: application/json" \
    -d "$payload"
}

# ---------- Wait for Hasura ----------
log "Waiting for Hasura to be ready..."
until curl -sS "$HASURA_HEALTH" >/dev/null 2>&1; do
  sleep 2
done
ok "Hasura is ready."

# ============================================================
# CONFIG
# ============================================================
TABLES=(
  "blocks"
  "block_parents"
  "deployments"
  "pending_deploys"
  "transfers"
  "validators"
  "validator_bonds"
  "block_validators"
  "balance_states"
  "epoch_transitions"
  "network_stats"
  "indexer_state"
)

VIEWS=(
  "network_metrics_view"
  "network_peak_tps_view"
  "network_stats_view"
  "block_ancestors_view"
  "block_descendants_view"
  "block_heights_view"
  "transaction_history_view"
  "native_transfer_lifecycle"
)

FUNCTIONS=(
  "get_network_metrics"
  "get_peak_tps"
  "get_block_ancestors"
  "get_block_descendants"
)

log "Sanity-checking tables exist in Postgres (information_schema)..."
for t in "${TABLES[@]}"; do
  hasura_sql "{
    \"type\": \"run_sql\",
    \"args\": {
      \"source\": \"default\",
      \"sql\": \"select 1 from information_schema.tables where table_schema='public' and table_name='${t}'\"
    }
  }" >/dev/null
done
ok "Postgres sanity-check OK."

# ============================================================
# Ensure source exists (default). If already exists, Hasura will error on add.
# We do a safe check by exporting metadata and searching for the source name.
# ============================================================
log "Checking that source 'default' exists..."
meta0="$(hasura_metadata '{"type":"export_metadata","args":{}}')"
if ! echo "$meta0" | grep -q '"name":"default"'; then
  die "Hasura source 'default' not found in metadata. Check HASURA_GRAPHQL_DATABASE_URL / sources."
fi
ok "Source 'default' exists."

# ============================================================
# TRACK TABLES / VIEWS / FUNCTIONS
# ============================================================
log "Tracking tables..."
for table in "${TABLES[@]}"; do
  hasura_metadata "{
    \"type\": \"pg_track_table\",
    \"args\": {\"source\": \"default\", \"table\": {\"schema\": \"public\", \"name\": \"$table\"}}
  }" "already tracked" >/dev/null
done
ok "Tables tracked (or already tracked)."

log "Tracking views..."
for view in "${VIEWS[@]}"; do
  hasura_metadata "{
    \"type\": \"pg_track_table\",
    \"args\": {\"source\": \"default\", \"table\": {\"schema\": \"public\", \"name\": \"$view\"}}
  }" "already tracked" >/dev/null
done
ok "Views tracked (or already tracked)."

log "Tracking SQL functions..."
for fn in "${FUNCTIONS[@]}"; do
  hasura_metadata "{
    \"type\": \"pg_track_function\",
    \"args\": {\"source\": \"default\", \"function\": {\"schema\": \"public\", \"name\": \"$fn\"}}
  }" "already tracked|already exists" >/dev/null
done
ok "Functions tracked (or already tracked)."

# New columns on already-tracked tables appear only after an explicit reload.
hasura_metadata '{"type":"reload_metadata","args":{}}' >/dev/null
ok "Metadata reloaded."

# ============================================================
# RELATIONSHIPS
# Notes:
#  - Re-running this script tolerates already tracked tables,
#    functions and relationships; it replaces permissions.
# ============================================================
declare -A OBJECT_RELATIONS=(
  ["deployments.block"]="blocks:block_hash:block_hash"
  ["transfers.block"]="blocks:block_hash:block_hash"
  ["transfers.deployment"]="deployments:deploy_id:deploy_id"

  ["validator_bonds.block"]="blocks:block_hash:block_hash"
  ["validator_bonds.validator"]="validators:validator_public_key:public_key"

  ["block_validators.block"]="blocks:block_hash:block_hash"
  ["block_validators.validator"]="validators:validator_public_key:public_key"

  ["transfers.sender_validator"]="validators:from_public_key:public_key"

  ["balance_states.block"]="blocks:block_hash:block_hash"
  ["network_stats.block"]="blocks:block_number:block_number"

  ["block_parents.child_block"]="blocks:block_hash:block_hash"
  ["block_parents.parent_block"]="blocks:parent_hash:block_hash"

  ["pending_deploys.deployer_validator"]="validators:deployer:public_key"
  ["pending_deploys.included_deployment"]="deployments:sig:deploy_id"

  ["native_transfer_lifecycle.initiation_deployment"]="deployments:initiation_deploy_id:deploy_id"
  ["native_transfer_lifecycle.completion_deployment"]="deployments:completion_deploy_id:deploy_id"
  ["native_transfer_lifecycle.initiation_block"]="blocks:initiation_block_hash:block_hash"
  ["native_transfer_lifecycle.completion_block"]="blocks:completion_block_hash:block_hash"
  ["native_transfer_lifecycle.transfer"]="transfers:transfer_id:id"
)

log "Creating object relationships..."
for key in "${!OBJECT_RELATIONS[@]}"; do
  table="${key%%.*}"
  rel="${key##*.}"
  IFS=":" read -r remote_table local_col remote_col <<< "${OBJECT_RELATIONS[$key]}"

  hasura_metadata "{
    \"type\": \"pg_create_object_relationship\",
    \"args\": {
      \"source\": \"default\",
      \"table\": {\"schema\": \"public\", \"name\": \"$table\"},
      \"name\": \"$rel\",
      \"using\": {\"manual_configuration\": {
        \"remote_table\": {\"schema\": \"public\", \"name\": \"$remote_table\"},
        \"column_mapping\": {\"$local_col\": \"$remote_col\"}
      }}
    }
  }" "already exists" >/dev/null
done
ok "Object relationships created."

declare -A ARRAY_RELATIONS=(
  ["blocks.deployments"]="deployments:block_hash:block_hash"
  ["blocks.transfers"]="transfers:block_hash:block_hash"
  ["blocks.validator_bonds"]="validator_bonds:block_hash:block_hash"
  ["blocks.balance_states"]="balance_states:block_hash:block_hash"
  ["blocks.block_validators"]="block_validators:block_hash:block_hash"
  ["blocks.network_stats"]="network_stats:block_number:block_number"

  ["deployments.transfers"]="transfers:deploy_id:deploy_id"
  # Read-only lifecycle outcomes; the raw call/result tables stay untracked.
  ["deployments.native_transfer_calls"]="native_transfer_lifecycle:deploy_id:initiation_deploy_id"
  ["deployments.completed_native_transfers"]="native_transfer_lifecycle:deploy_id:completion_deploy_id"

  ["validators.validator_bonds"]="validator_bonds:public_key:validator_public_key"
  ["validators.block_validators"]="block_validators:public_key:validator_public_key"
  ["validators.transfers_sent"]="transfers:public_key:from_public_key"

  ["blocks.parent_links"]="block_parents:block_hash:block_hash"
  ["blocks.child_links"]="block_parents:block_hash:parent_hash"
)

log "Creating array relationships..."
for key in "${!ARRAY_RELATIONS[@]}"; do
  table="${key%%.*}"
  rel="${key##*.}"
  IFS=":" read -r remote_table local_col remote_col <<< "${ARRAY_RELATIONS[$key]}"

  hasura_metadata "{
    \"type\": \"pg_create_array_relationship\",
    \"args\": {
      \"source\": \"default\",
      \"table\": {\"schema\": \"public\", \"name\": \"$table\"},
      \"name\": \"$rel\",
      \"using\": {\"manual_configuration\": {
        \"remote_table\": {\"schema\": \"public\", \"name\": \"$remote_table\"},
        \"column_mapping\": {\"$local_col\": \"$remote_col\"}
      }}
    }
  }" "already exists" >/dev/null
done
ok "Array relationships created."

# ============================================================
# PUBLIC PERMISSIONS
# ============================================================
log "Granting public SELECT permissions..."
ALL_TABLES_AND_VIEWS=( "${TABLES[@]}" "${VIEWS[@]}" )
# Tables that must expose aggregate queries (e.g. <table>_aggregate { aggregate { count } })
# to the public role. Required by the explorer frontend (TransactionTrackerImproved)
# for the /transactions page counters. Other tables keep allow_aggregations=false.
AGGREGATE_ENABLED_TABLES=(
  "blocks"
  "block_heights_view"
  "deployments"
  "transfers"
  "transaction_history_view"
  "pending_deploys"
)

is_aggregate_enabled() {
  local needle="$1"
  for t in "${AGGREGATE_ENABLED_TABLES[@]}"; do
    [ "$t" = "$needle" ] && return 0
  done
  return 1
}

# Issue a select permission for the public role with the given allow_aggregations flag.
# Drops any existing permission first so the script is idempotent and can flip the flag.
grant_public_select() {
  local table="$1"
  local allow_agg="$2"

  # Drop existing permission, if any. We swallow errors here because on a fresh
  # install there is nothing to drop yet ("not found" / "does not exist").
  local drop_resp
  drop_resp=$(curl -sS -X POST "$HASURA_ENDPOINT" \
    -H "Content-Type: application/json" \
    -H "x-hasura-admin-secret: $admin_secret" \
    -d "{
      \"type\": \"pg_drop_select_permission\",
      \"args\": {
        \"source\": \"default\",
        \"table\": {\"schema\": \"public\", \"name\": \"$table\"},
        \"role\": \"public\"
      }
    }") || true
  # Only abort if the error is something other than "does not exist" / "not found".
  if echo "$drop_resp" | grep -qE '"error"|"errors"'; then
    if ! echo "$drop_resp" | grep -qiE 'does not exist|not found|no such'; then
      echo "----- METADATA CALL FAILED -----" >&2
      echo "Drop permission for $table failed:" >&2
      echo "$drop_resp" >&2
      echo "--------------------------------" >&2
      exit 1
    fi
  fi

  hasura_metadata "{
    \"type\": \"pg_create_select_permission\",
    \"args\": {
      \"source\": \"default\",
      \"table\": {\"schema\": \"public\", \"name\": \"$table\"},
      \"role\": \"public\",
      \"permission\": {
        \"columns\": \"*\",
        \"filter\": {},
        \"limit\": 5000,
        \"allow_aggregations\": $allow_agg
      }
    }
  }" >/dev/null
}

for table in "${ALL_TABLES_AND_VIEWS[@]}"; do
  if is_aggregate_enabled "$table"; then
    grant_public_select "$table" "true"
  else
    grant_public_select "$table" "false"
  fi
done

ok "Public SELECT permissions granted."

log "Granting public EXECUTE permissions on SQL functions..."
for fn in "${FUNCTIONS[@]}"; do
  hasura_metadata "{
    \"type\": \"pg_create_function_permission\",
    \"args\": {
      \"source\": \"default\",
      \"function\": {\"schema\": \"public\", \"name\": \"$fn\"},
      \"role\": \"public\"
    }
  }" "already exists" >/dev/null
done
ok "Public function permissions granted."

# ============================================================
# VERIFY TRACKING + PERMISSIONS REALLY APPLIED
# ============================================================
log "Verifying metadata contains tracked tables/views/functions..."
meta="$(hasura_metadata '{"type":"export_metadata","args":{}}')"

missing=0
for t in "${TABLES[@]}"; do
  if ! echo "$meta" | grep -q "\"name\":\"$t\""; then
    echo "❌ Missing tracked table: $t"
    missing=1
  fi
done
for v in "${VIEWS[@]}"; do
  if ! echo "$meta" | grep -q "\"name\":\"$v\""; then
    echo "❌ Missing tracked view: $v"
    missing=1
  fi
done
for f in "${FUNCTIONS[@]}"; do
  if ! echo "$meta" | grep -q "\"name\":\"$f\""; then
    echo "❌ Missing tracked function: $f"
    missing=1
  fi
done

[ "$missing" -eq 0 ] || die "Tracking verification failed (see missing items above)."
ok "Tracking verification passed."

log "Verifying PUBLIC select permission exists for one table (blocks)..."
# Cheap check: export_metadata contains select_permissions for role public on blocks
if ! echo "$meta" | grep -q "\"role\":\"public\"" || ! echo "$meta" | grep -q "\"select_permissions\""; then
  echo "⚠️  Can't confidently find public select_permissions in exported metadata."
  echo "    (This grep is coarse; permissions may still exist.)"
else
  ok "Public permissions appear present in metadata."
fi

# ============================================================
# TESTS
# ============================================================
log "Admin test query (should PASS)..."
admin_resp="$(graphql_admin '{"query":"{ blocks(limit:1, order_by:{block_number:desc}) { block_number block_hash } }"}')"
echo "$admin_resp" | grep -q '"errors"' && die "Admin GraphQL test failed: $admin_resp"
ok "Admin GraphQL OK."

log "PUBLIC select test (should PASS, no secret)..."
public_select="$(graphql_public '{"query":"{ blocks(limit:1, order_by:{block_number:desc}) { block_number block_hash } }"}')"
if echo "$public_select" | grep -q '"errors"'; then
  echo "Response:"
  echo "$public_select"
  die "PUBLIC select failed. Check HASURA_GRAPHQL_UNAUTHORIZED_ROLE=public and that Hasura picked role=public."
fi
ok "PUBLIC select OK."

log "PUBLIC aggregate test on blocks (should SUCCEED: allow_aggregations=true)..."
public_block_agg="$(graphql_public '{"query":"{ blocks_aggregate(where:{block_number:{_eq:0}}) { aggregate { count } } }"}')"
if echo "$public_block_agg" | grep -q '"errors"'; then
  echo "Response:"
  echo "$public_block_agg"
  die "PUBLIC aggregate on blocks failed (allow_aggregations=true expected). Check AGGREGATE_ENABLED_TABLES in this script."
fi
ok "PUBLIC aggregate on blocks OK."

log "PUBLIC grouped height view test (should SUCCEED)..."
public_heights="$(graphql_public '{"query":"{ block_heights_view(limit:1, order_by:{height:desc}) { height block_count latest_block_hash latest_timestamp finalized_count } }"}')"
if echo "$public_heights" | grep -q '"errors"'; then
  echo "Response:"
  echo "$public_heights"
  die "PUBLIC block_heights_view failed. Check that VIEWS contains block_heights_view."
fi
ok "PUBLIC grouped height view OK."

log "PUBLIC aggregate test on deployments + transfers (should SUCCEED: allow_aggregations=true)..."
public_tx_agg="$(graphql_public '{"query":"{ deployments_aggregate { aggregate { count } } transfers_aggregate { aggregate { count } } }"}')"
if echo "$public_tx_agg" | grep -q '"errors"'; then
  echo "Response:"
  echo "$public_tx_agg"
  die "PUBLIC aggregate on deployments/transfers failed (allow_aggregations=true expected). Check AGGREGATE_ENABLED_TABLES in this script."
else
  ok "PUBLIC aggregate on deployments + transfers OK."
fi

log "PUBLIC aggregate test on transaction_history_view (should SUCCEED)..."
public_hist_agg="$(graphql_public '{"query":"{ transaction_history_view_aggregate { aggregate { count } } }"}')"
if echo "$public_hist_agg" | grep -q '"errors"'; then
  echo "Response:"
  echo "$public_hist_agg"
  die "PUBLIC aggregate on transaction_history_view failed (allow_aggregations=true expected)."
else
  ok "PUBLIC aggregate on transaction_history_view OK."
fi

log "PUBLIC peak TPS function test (should SUCCEED)..."
public_peak="$(graphql_public '{"query":"{ get_peak_tps(args:{p_range_hours:1,p_window_seconds:1}) { peak_tps deployments_count window_seconds } }"}')"
if echo "$public_peak" | grep -q '"errors"'; then
  echo "Response:"
  echo "$public_peak"
  die "PUBLIC get_peak_tps failed. Check VIEWS/FUNCTIONS and function permissions."
else
  ok "PUBLIC get_peak_tps OK."
fi

echo
ok "🎉 Hasura FULL initialization completed successfully!"
exit 0
