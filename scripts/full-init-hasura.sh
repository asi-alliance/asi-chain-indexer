#!/usr/bin/env bash
# Adapted from asi-alliance/asi-chain-indexer-python, scripts/full-init-hasura.sh
# at 52b7126bb74df9c223a784c9582bf0bd0e9cde2d (Apache-2.0).
# Keep the Explorer metadata and public role in sync with the Rust migrations.
set -euo pipefail

HASURA_BASE="${HASURA_BASE:-http://127.0.0.1:8080}"
HASURA_ENDPOINT="${HASURA_ENDPOINT:-$HASURA_BASE/v1/metadata}"
HASURA_GRAPHQL="${HASURA_GRAPHQL:-$HASURA_BASE/v1/graphql}"
HASURA_HEALTH="${HASURA_HEALTH:-$HASURA_BASE/healthz}"
admin_secret="${HASURA_GRAPHQL_ADMIN_SECRET:-${HASURA_ADMIN_SECRET:?Export HASURA_ADMIN_SECRET before initialization}}"

die() { echo "$*" >&2; exit 1; }
log() { echo "$*"; }
ok() { echo "$*"; }

command -v jq >/dev/null || die "Install jq to validate Hasura responses."
http=(curl -sS --connect-timeout 5 --max-time 30)
log "Waiting for Hasura..."
for attempt in {1..60}; do
  if "${http[@]}" -f --max-time 3 "$HASURA_HEALTH" >/dev/null 2>&1; then
    break
  fi
  (( attempt < 60 )) || die "Hasura did not become ready."
  sleep 2
done

# Hasura returns HTTP 400 for objects that are already tracked. Only tolerate
# the expected conflict for the operation being retried.
hasura_metadata() {
  local payload="$1" allow_existing="${2:-}" resp
  resp=$("${http[@]}" "$HASURA_ENDPOINT" \
    -H "Content-Type: application/json" \
    -H "x-hasura-admin-secret: $admin_secret" \
    -d "$payload") || die "Hasura metadata request failed."
  if jq -e 'type == "object" and .message == "success"' <<<"$resp" >/dev/null; then
    return 0
  fi
  if [[ -n "$allow_existing" ]] && jq -e --arg pattern "$allow_existing" \
    '(.error // "") | test($pattern; "i")' <<<"$resp" >/dev/null; then
    return 0
  fi
  jq -r '.error // "Unexpected Hasura metadata response"' <<<"$resp" >&2
  die "Failed to apply $(jq -r '.type' <<<"$payload")."
}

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

  hasura_metadata "{
    \"type\": \"pg_drop_select_permission\",
    \"args\": {
      \"source\": \"default\",
      \"table\": {\"schema\": \"public\", \"name\": \"$table\"},
      \"role\": \"public\"
    }
  }" "does not exist|not found|no such" >/dev/null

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

# Verify the unauthenticated schema, including the aggregate allowlist.
for table in "${AGGREGATE_ENABLED_TABLES[@]}"; do
  if ! "${http[@]}" -f "$HASURA_GRAPHQL" -H "Content-Type: application/json" \
    -d "{\"query\":\"{ ${table}_aggregate(limit: 1) { aggregate { count } } }\"}" |
    jq -e '.errors == null and (.data[] | .aggregate.count != null)' >/dev/null; then
    die "Public aggregate query failed for $table."
  fi
done

query='{
  blocks(limit: 1) { block_number block_hash deployments(limit: 1) { deploy_id } }
  block_heights_view(limit: 1) { height block_count latest_block_hash latest_timestamp finalized_count }
  get_peak_tps(args: {p_range_hours: 1, p_window_seconds: 1}) { peak_tps deployments_count window_seconds }
}'
"${http[@]}" -f "$HASURA_GRAPHQL" -H "Content-Type: application/json" \
  -d "$(jq -nc --arg query "$query" '{query: $query}')" |
  jq -e '.errors == null and .data.blocks != null and .data.block_heights_view != null and .data.get_peak_tps != null' \
    >/dev/null || die "Public GraphQL verification failed."
ok "Hasura metadata and public GraphQL queries verified."
