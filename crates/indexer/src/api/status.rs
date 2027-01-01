use super::{ApiError, CacheKey, HttpResult, Shared};
use axum::{
    Json,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::atomic::Ordering, time::Duration};

fn timestamp() -> String {
    Utc::now()
        .naive_utc()
        .format("%Y-%m-%dT%H:%M:%S%.6f")
        .to_string()
}

pub(super) async fn health() -> Json<Value> {
    Json(json!({
        "status":"healthy",
        "timestamp":timestamp(),
        "version":env!("CARGO_PKG_VERSION")
    }))
}
pub(super) async fn ready(State(s): State<Shared>) -> Response {
    let database = sqlx::query("SELECT 1").execute(&s.db).await.is_ok();
    // The sync loop probes the observer every cycle. Answer from that observation
    // while it is fresh and probe only when it is stale, so a readiness probe adds
    // no node request of its own.
    let observation = s.metrics.observation();
    let max_age = Duration::from_secs(30).max(s.config.interval * 2);
    let fresh = observation.observed.is_some_and(|at| {
        Utc::now()
            .signed_duration_since(at)
            .to_std()
            .is_ok_and(|age| age <= max_age)
    });
    let node = if fresh {
        observation.reachable
    } else {
        s.node
            .last_finalized_block()
            .await
            .is_ok_and(|v| !v.is_null())
    };
    let ready = database && node;
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let payload = json!({
        "ready": ready,
        "checks": {"database": database, "node": node, "rchain_node": node},
        "timestamp": timestamp()
    });
    (status, Json(payload)).into_response()
}

// Count stored deploy inclusions using their containing block's timestamp.
// Backfilling old blocks must not make wall-clock catch-up look like chain TPS.
async fn chain_rate(s: &Shared) -> Result<(Option<i64>, Option<f64>), sqlx::Error> {
    let sql = "WITH tip AS (SELECT max(timestamp) AS ts FROM blocks WHERE block_number > 0)
        SELECT ts, CASE WHEN ts IS NOT NULL THEN (
            SELECT count(*)::float8 / 60
            FROM blocks b JOIN deployments d USING (block_hash)
            WHERE b.block_number > 0 AND b.timestamp <= ts
              AND b.timestamp >= greatest(ts::numeric - 59999, '-9223372036854775808')::bigint
        ) END FROM tip";
    let result = sqlx::query_as(sql).fetch_one(&s.db).await;
    let (end, rate) = result.as_ref().copied().unwrap_or_default();
    s.metrics.update_chain_rate(end, rate);
    result
}
pub(super) async fn metrics(State(s): State<Shared>) -> Response {
    let (replay, rate) = tokio::join!(crate::replay::status(&s.db), chain_rate(&s));
    match replay {
        Ok(report) => {
            s.metrics.replay_status(&report);
            s.metrics
                .set_completed(report["height"].as_i64().unwrap_or(-1));
        }
        Err(e) => {
            s.metrics.replay_status(&Value::Null);
            s.metrics.cursor_unavailable();
            tracing::warn!(error=%e,"Cannot read indexer cursor for scrape");
        }
    }
    if let Err(e) = rate {
        tracing::warn!(error=%e,"Cannot calculate indexed chain TPS");
    }
    match s.metrics.encode() {
        Ok(text) => (
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            text,
        )
            .into_response(),
        Err(err) => {
            tracing::error!(error=%err,"Cannot encode Prometheus metrics");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "# Error generating metrics\n",
            )
                .into_response()
        }
    }
}

fn coverage(state: &Value) -> Value {
    let classified = state["classified_hashes"].as_array();
    let mut hashes: HashSet<&str> = classified
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut last = None;
    let mut count = 0;
    for (height, entries) in state["heights"].as_object().into_iter().flatten() {
        if let Ok(height) = height.parse::<i64>() {
            last = Some(last.map_or(height, |v: i64| v.max(height)));
            count += 1;
            hashes.extend(
                entries
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            );
        }
    }
    json!({"pruned_heights":count,"pruned_hashes":hashes.len(),"classified_hashes":classified.map_or(0,Vec::len),
        "degraded_blocks":state["degraded_blocks"].as_object().map_or(0,|v|v.len()),
        "prune_floor":state["prune_floor"],"last_pruned_height":last,"updated_at":state["updated_at"]})
}
async fn status_data(s: &Shared) -> Result<Value, ApiError> {
    let counts_sql = "SELECT jsonb_build_object(
            'total_blocks', (SELECT count(*) FROM blocks),
            'total_deployments', (SELECT count(*) FROM deployments),
            'total_transfers', (SELECT count(*) FROM transfers))";
    let counts = s
        .cached(CacheKey::Counts, async {
            Ok(sqlx::query_scalar(counts_sql).fetch_one(&s.db).await?)
        })
        .await?;
    let mut database = (*counts).clone();
    let state_sql = "SELECT
            (SELECT count(*) FROM validators), EXISTS(SELECT 1 FROM blocks WHERE block_number=0),
            COALESCE((SELECT jsonb_object_agg(key,value) FROM indexer_state WHERE key IN
            ('initial_history_height','observer_identity','block_finality_status','block_finality_history_status','block_coverage')),'{}'::jsonb)";
    let (validators, has_genesis, state) = sqlx::query_as::<_, (i64, bool, Value)>(state_sql)
        .fetch_one(&s.db)
        .await?;
    database["total_validators"] = json!(validators);
    let decode = |key: &str| {
        state[key]
            .as_str()
            .and_then(|v| serde_json::from_str::<Value>(v).ok())
            .unwrap_or_default()
    };
    // Coverage and cursor must come from the same PostgreSQL snapshot.
    let mut replay = crate::replay::status(&s.db).await?;
    let last_indexed = replay["height"].as_i64().unwrap_or(-1);
    let last_sync = replay
        .as_object_mut()
        .and_then(|r| r.remove("last_sync_time"));
    let node = s.metrics.observation();
    let tip = node.tip.filter(|_| node.reachable);
    let cfg = &s.config;
    let initial_height = state["initial_history_height"]
        .as_str()
        .and_then(|v| v.parse::<i64>().ok());
    let percentage = tip
        .filter(|v| *v > 0)
        .map_or(0., |v| last_indexed as f64 / v as f64 * 100.);
    let from_genesis = if last_indexed >= 0 {
        has_genesis
    } else {
        initial_height.unwrap_or(cfg.start) == 0
    };
    replay["enabled"] = json!(cfg.transfers);
    replay["workers"] = json!(cfg.replay.workers);
    if cfg.replay.workers > 0 {
        replay["worker_response_limit_bytes"] = json!(cfg.replay.response_limit);
    }
    if !cfg.transfers {
        replay["complete_through"] = Value::Null;
    }
    Ok(json!({
        "transfer_replay":replay,
        "indexer": {
            "version": env!("CARGO_PKG_VERSION"), "indexer_type": "grpc",
            "running": s.metrics.running.load(Ordering::Relaxed),
            "last_indexed_block": last_indexed, "last_sync_time": last_sync,
            "sync_lag": tip.map(|v| v.saturating_sub(last_indexed).max(0)),
            "sync_percentage": percentage, "syncing_from_genesis": from_genesis
        },
        "coverage": coverage(&decode("block_coverage")),
        "replay": s.metrics.replay(),
        "block_finality": {
            "recent": decode("block_finality_status"), "history": decode("block_finality_history_status")
        },
        "observer_identity": decode("observer_identity"), "database": database,
        "config": {"node_protocol_profile":cfg.protocol.to_string(), "sync_interval": cfg.interval.as_secs_f64(), "batch_size": cfg.batch,
            "trace_max_response_bytes": cfg.trace_limit,
            "start_from_block": cfg.start, "initial_history_height": initial_height},
        "client": {"node_host": cfg.host, "grpc_port": cfg.grpc, "http_port": cfg.http},
        "node": {
            "connected": node.reachable, "host": cfg.host, "latest_block": tip,
            "latest_block_observed_at": node.observed.map(|v| v.to_rfc3339_opts(SecondsFormat::Micros, false))
        },
        "timestamp": timestamp()
    }))
}
pub(super) async fn status(State(s): State<Shared>) -> Json<Value> {
    Json(
        status_data(&s)
            .await
            .unwrap_or_else(|_| json!({"error":"Internal server error","timestamp":timestamp()})),
    )
}
pub(super) async fn network(State(s): State<Shared>) -> HttpResult {
    // The historical view caps its total at 100. Count all stored blocks and
    // estimate the mean interval from distinct, non-genesis heights.
    let summary_sql = "SELECT count(*), min(timestamp), max(timestamp),
            (max(timestamp) FILTER (WHERE block_number > 0)::numeric
             - min(timestamp) FILTER (WHERE block_number > 0)::numeric)::float8
            / 1000 / nullif(greatest(count(DISTINCT block_number) FILTER (WHERE block_number > 0) - 1, 0), 0)
        FROM blocks";
    let (total, earliest, latest, average) =
        sqlx::query_as::<_, (i64, Option<i64>, Option<i64>, Option<f64>)>(summary_sql)
            .fetch_one(&s.db)
            .await?;
    let validators: (i64, Option<i64>) = sqlx::query_as(
        "SELECT count(*),max(blocks) FROM (SELECT count(*) blocks FROM blocks GROUP BY proposer) v",
    )
    .fetch_one(&s.db)
    .await?;
    let types_sql = "SELECT to_jsonb(d) FROM (
            SELECT deployment_type, count(*) count FROM deployments WHERE deployment_type IS NOT NULL
            GROUP BY deployment_type ORDER BY count DESC, deployment_type
        ) d";
    let types: Vec<Value> = sqlx::query_scalar(types_sql).fetch_all(&s.db).await?;
    let (end, rate) = chain_rate(&s).await?;
    let average = average.unwrap_or(0.);
    let per_interval = |seconds: f64| {
        if average > 0. {
            (seconds / average * 100.).round() / 100.
        } else {
            0.
        }
    };
    Ok(Json(json!({
        "network": {
            "total_blocks": total, "avg_block_time_seconds": average,
            "blocks_per_hour": per_interval(3600.), "blocks_per_day": per_interval(86400.),
            "earliest_block_time": earliest, "latest_block_time": latest,
            "chain_deployments_per_second": rate, "chain_tps_window_end_ms": end
        },
        "indexer": {"indexing_deployments_per_second": s.metrics.indexing_rate()},
        "validators": {"total": validators.0, "max_blocks_by_single_validator": validators.1},
        "deployments": {"by_type": types}, "timestamp": timestamp()
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlapping_pruned_sets() {
        let state = json!({"heights":{"2":["a","b"],"10":["b","c"]},"classified_hashes":["b","d"],"degraded_blocks":{"b":{}},"prune_floor":12});
        assert_eq!(
            coverage(&state),
            json!({"pruned_heights":2,"pruned_hashes":4,"last_pruned_height":10,"prune_floor":12,"classified_hashes":2,"degraded_blocks":1,"updated_at":null})
        );
    }
}
