//! Optional durable native-transfer replay. The writer session lock permits
//! one dispatcher per database. Jobs stay pending until their ledger commit.
use crate::{
    config::setting,
    metrics::Metrics,
    node::{NodeClient, ReplayHistoryGone},
    storage::Store,
    trace,
};
use anyhow::{Result, ensure};
use serde_json::Value;
use sqlx::PgPool;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{task::JoinSet, time::sleep};

#[derive(Clone, Copy)]
pub struct Settings {
    pub workers: usize,
    pub budget: usize,
    pub attempts: i32,
}
impl Settings {
    pub fn from_env() -> Result<Self> {
        let config = Self {
            workers: setting("TRANSFER_REPLAY_WORKERS", 0)?,
            budget: setting("TRANSFER_REPLAY_BUDGET_BYTES", 128 * 1024 * 1024)?,
            attempts: setting("TRANSFER_REPLAY_ATTEMPTS", 5)?,
        };
        ensure!(config.workers <= 8, "TRANSFER_REPLAY_WORKERS must be 0..8");
        ensure!(
            (config.workers.max(1)..=i32::MAX as usize).contains(&config.budget),
            "invalid TRANSFER_REPLAY_BUDGET_BYTES"
        );
        ensure!(
            (1..=100).contains(&config.attempts),
            "TRANSFER_REPLAY_ATTEMPTS must be 1..100"
        );
        Ok(config)
    }
}

pub async fn mark_gap<'a>(db: impl sqlx::PgExecutor<'a>, key: &str, height: i64) -> Result<()> {
    sqlx::query(
        "INSERT INTO indexer_state(key,value) VALUES($1,$2::bigint::text)
        ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=now()
        WHERE indexer_state.value::bigint > $2",
    )
    .bind(key)
    .bind(height)
    .execute(db)
    .await?;
    Ok(())
}

/// Repair visits stored blocks only. Keep evidence of a skipped prefix or
/// pruned ancestry even when every available replay has been verified.
pub async fn finish_repair(pool: &PgPool, partial: bool) -> Result<()> {
    let mut tx = pool.begin().await?;
    if partial {
        mark_gap(&mut *tx, "transfer_gap_from", 0).await?;
    }
    sqlx::query("UPDATE indexer_state SET value='0',updated_at=now() WHERE key='native_transfer_backfill_required'").execute(&mut *tx).await?;
    sqlx::query("DELETE FROM indexer_state WHERE key='transfer_unverified_from'")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn ensure_drained(pool: &PgPool) -> Result<()> {
    let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM transfer_replay_jobs)")
        .fetch_one(pool)
        .await?;
    ensure!(
        !pending,
        "drain unfinished transfer jobs with TRANSFER_REPLAY_WORKERS enabled first"
    );
    Ok(())
}

pub async fn requeue(pool: &PgPool, hash: &str) -> Result<()> {
    let result = sqlx::query(
        "UPDATE transfer_replay_jobs SET state='pending',next_attempt=now(),attempts=0,failure=NULL
         WHERE block_hash=$1 AND state IN ('gone','exhausted')",
    )
    .bind(hash)
    .execute(pool)
    .await?;
    ensure!(
        result.rows_affected() == 1,
        "no stopped transfer replay for that block"
    );
    Ok(())
}

// The per-worker share is reserved in full. There is no channel of fetched
// reports behind the decoder and no connection is held across an observer call.
async fn process(
    store: &Store,
    node: &NodeClient,
    hash: &str,
    limit: usize,
    metrics: &Metrics,
) -> Result<u64, &'static str> {
    let deploys = store.replay_deploys(hash).await.map_err(|_| "database")?;
    let reports = if deploys.is_empty() {
        vec![]
    } else {
        let started = Instant::now();
        let fetched = async {
            let mut response = node.trace_response(hash).await.map_err(|err| {
                if err.is::<ReplayHistoryGone>() {
                    "gone"
                } else {
                    "observer"
                }
            })?;
            if response
                .content_length()
                .is_some_and(|len| len > limit as u64)
            {
                return Err("oversized");
            }
            let mut wire = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| "observer")? {
                metrics.replay_bytes.inc_by(chunk.len() as u64);
                if chunk.len() > limit - wire.len() {
                    return Err("oversized");
                }
                if wire.len() + chunk.len() > wire.capacity() {
                    let target = (wire.capacity() * 2)
                        .max(wire.len() + chunk.len())
                        .min(limit);
                    wire.try_reserve_exact(target - wire.len())
                        .map_err(|_| "memory")?;
                }
                wire.extend_from_slice(&chunk);
            }
            Ok::<_, &'static str>(wire)
        }
        .await;
        metrics.node_request("trace", started.elapsed().as_secs_f64());
        let wire = fetched?;
        let ids = deploys
            .iter()
            .map(|d| d["sig"].as_str().ok_or("identity"))
            .collect::<Result<Vec<_>, _>>()?;
        let started = Instant::now();
        let decoded = trace::decode(&wire, hash, &ids);
        metrics.stage("trace_decode", started.elapsed().as_secs_f64());
        decoded.map_err(|_| "invalid")?
    };
    let started = Instant::now();
    let result = store.publish_replay(hash, &deploys, reports).await;
    metrics.stage("transfer_write", started.elapsed().as_secs_f64());
    result.map_err(|err| {
        tracing::warn!(block_hash=hash,error=%err,"transfer replay commit failed");
        "ledger"
    })
}

pub(crate) async fn attempt(
    store: &Store,
    node: &NodeClient,
    metrics: &Metrics,
    hash: &str,
    settings: Settings,
) -> Result<()> {
    match process(
        store,
        node,
        hash,
        settings.budget / settings.workers,
        metrics,
    )
    .await
    {
        Ok(count) => metrics.replayed(count),
        Err(reason) => {
            if reason == "gone" {
                metrics.replay_gone();
            }
            let state: String = sqlx::query_scalar(
                "UPDATE transfer_replay_jobs SET attempts=attempts+1,failure=$2,
                 state=CASE WHEN $2='gone' THEN 'gone' WHEN attempts+1 >= $3 THEN 'exhausted' ELSE 'pending' END,
                 next_attempt=clock_timestamp()+make_interval(secs=>least(60,1<<least(attempts,6)))
                 WHERE block_hash=$1 AND state='pending' RETURNING state")
                .bind(hash).bind(reason).bind(settings.attempts).fetch_one(&store.pool).await?;
            tracing::warn!(
                block_hash = hash,
                reason,
                state,
                "transfer replay incomplete"
            );
        }
    }
    Ok(())
}

pub async fn run(
    store: Store,
    node: NodeClient,
    metrics: Arc<Metrics>,
    settings: Settings,
) -> Result<()> {
    let wake = store.replay_wake.as_ref().expect("queue enabled");
    let mut running = Vec::new();
    let mut tasks = JoinSet::new();
    loop {
        if running.len() < settings.workers {
            match store
                .ready_replays(&running, settings.workers - running.len())
                .await
            {
                Ok(hashes) => {
                    for hash in hashes {
                        running.push(hash.clone());
                        let (db, node, metrics) = (store.clone(), node.clone(), metrics.clone());
                        tasks.spawn(async move {
                            let outcome = attempt(&db, &node, &metrics, &hash, settings).await;
                            (hash, outcome)
                        });
                    }
                }
                Err(error) => tracing::warn!(%error,"transfer replay scheduling failed"),
            }
        }
        tokio::select! {
            Some(result)=tasks.join_next(), if !tasks.is_empty() => {
                let (hash,outcome)=result?;
                running.retain(|h| h!=&hash);
                if let Err(error)=outcome {
                    tracing::warn!(%error,"could not save replay retry");
                    sleep(Duration::from_secs(1)).await;
                }
            },
            _=wake.notified(), if running.len()<settings.workers => {},
            _=sleep(Duration::from_millis(250)), if running.len()<settings.workers => {},
        }
    }
}

/// Read the cursor and outstanding jobs from one database snapshot. Never
/// advance transfer coverage past the first unresolved sibling or a known gap.
pub async fn status(pool: &PgPool) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar("WITH jobs AS (
          SELECT j.block_hash,j.block_number,j.queued_at,j.state,j.attempts,j.failure,j.next_attempt,
            EXISTS(SELECT FROM block_parents p JOIN transfer_replay_jobs parent
            ON parent.block_hash=p.parent_hash WHERE p.block_hash=j.block_hash) blocked
          FROM transfer_replay_jobs j),
        summary AS (
          SELECT count(*) FILTER(WHERE state='pending') pending,
             count(*) FILTER(WHERE state='pending' AND blocked) blocked,
             count(*) FILTER(WHERE state='pending' AND attempts>0) retrying,
             count(*) FILTER(WHERE state IN ('gone','exhausted')) stopped,
             min(block_number) first_pending,
             (SELECT value::bigint FROM indexer_state WHERE key='transfer_unverified_from') unverified_from,
             (SELECT value::bigint FROM indexer_state WHERE key='transfer_gap_from') gap_from,
             coalesce(max(extract(epoch FROM now()-queued_at)),0) oldest_seconds,
             (SELECT updated_at FROM indexer_state WHERE key='last_indexed_block') last_sync_time,
             (SELECT value::bigint FROM indexer_state WHERE key='last_indexed_block') height FROM jobs)
        SELECT to_jsonb(s) || jsonb_build_object(
            'complete_through',CASE WHEN height IS NOT NULL THEN least(height,first_pending-1,gap_from-1,unverified_from-1) END,
            'lag_blocks',greatest(0,height-first_pending+1),
            'partial', CASE WHEN gap_from IS NULL AND unverified_from IS NULL THEN 0 ELSE 1 END,
            'sample',coalesce((SELECT jsonb_agg(to_jsonb(sample)) FROM (
                SELECT block_hash,block_number,state,blocked,attempts,failure,next_attempt FROM jobs
                ORDER BY (state IN ('exhausted','gone')) DESC,block_number,block_hash LIMIT 10
            ) sample),'[]')) FROM summary s")
        .fetch_one(pool).await
}
