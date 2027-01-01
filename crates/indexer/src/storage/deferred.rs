//! Durable handoff between the ordered block writer and native transfer replay.
use super::*;
use crate::{replay::PublishOutcome, trace::DeployEvents};

pub(super) async fn enqueue(
    db: &mut PgConnection,
    hash: &str,
    height: i64,
    deploys: &[Value],
) -> Result<()> {
    // Deployment rows are keyed by signature and can change owner. Keep the
    // original order and only the two fields used during reconciliation.
    let observations: Vec<_> = deploys
        .iter()
        .map(|d| json!({"sig": d["sig"], "deployer": d["deployer"]}))
        .collect();
    sqlx::query(
        "INSERT INTO transfer_replay_jobs(block_hash,block_number,deploys) VALUES($1,$2,$3)",
    )
    .bind(hash)
    .bind(height)
    .bind(sqlx::types::Json(observations))
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn remove_stale_transfers(db: &mut PgConnection, ids: &[&str]) -> Result<()> {
    // A sibling may have just taken canonical ownership. Its old movements
    // must not be visible under the new owner while the new replay is pending.
    if !ids.is_empty() {
        let removed: Vec<i64> = sqlx::query_scalar(
            "WITH removed AS (DELETE FROM transfers WHERE deploy_id=ANY($1) RETURNING timestamp)
             SELECT DISTINCT timestamp FROM removed",
        )
        .bind(ids)
        .fetch_all(&mut *db)
        .await?;
        if !removed.is_empty() {
            let rows = removed
                .into_iter()
                .map(|ts| json!({"ts":ts}))
                .collect::<Vec<_>>();
            intents::reconcile_buckets(db, &rows).await?;
        }
    }
    Ok(())
}

impl Store {
    /// Every non-genesis block has a job, even an empty link in a chain.
    /// A response must never overtake an ancestor's call. Filter before LIMIT
    /// so a failed branch cannot hide ready siblings.
    pub(crate) async fn ready_replays(
        &self,
        running: &[String],
        limit: usize,
    ) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT j.block_hash FROM transfer_replay_jobs j
            WHERE j.state='pending' AND j.next_attempt <= now() AND j.block_hash<>ALL($1)
            AND j.unresolved_parents=0
            ORDER BY j.next_attempt,j.block_number,j.block_hash LIMIT $2",
        )
        .bind(running)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?)
    }

    pub(crate) async fn replay_deploys(&self, hash: &str) -> Result<Vec<Value>> {
        let sqlx::types::Json(deploys) = sqlx::query_scalar(
            "SELECT deploys FROM transfer_replay_jobs WHERE block_hash=$1 AND state='pending'",
        )
        .bind(hash)
        .fetch_one(&self.pool)
        .await?;
        Ok(deploys)
    }

    /// The caller holds no database connection while fetching and decoding.
    /// A crash before commit leaves both the observations and the job unchanged.
    pub(crate) async fn publish_replay(
        &self,
        hash: &str,
        deploys: &[Value],
        reports: Vec<DeployEvents>,
    ) -> Result<PublishOutcome> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 14852))")
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        let (height, time, decimals): (i64, i64, i32) = sqlx::query_as(
            "SELECT b.block_number,b.timestamp,b.token_decimals
             FROM transfer_replay_jobs j JOIN blocks b USING(block_hash,block_number)
             WHERE j.block_hash=$1 AND j.state='pending' AND j.deploys=$2 FOR UPDATE OF j",
        )
        .bind(hash)
        .bind(sqlx::types::Json(deploys))
        .fetch_one(&mut *tx)
        .await?;
        // A late sibling can lock our child in its enqueue trigger, then
        // compete for the same deployment. Lock children in the trigger's
        // order before taking any deployment locks. New children cannot
        // enqueue past the FOR UPDATE above until this transaction ends.
        let (parents, blocked, _children): (i64, bool, i64) = sqlx::query_as(
            "SELECT count(*), count(j.block_hash)>0,
                (SELECT count(*) FROM (
                    SELECT child.block_hash FROM block_parents edge
                    JOIN transfer_replay_jobs child ON child.block_hash=edge.block_hash
                    WHERE edge.parent_hash=$1
                    ORDER BY child.block_hash FOR NO KEY UPDATE OF child
                ) locked)
             FROM block_parents p LEFT JOIN transfer_replay_jobs j ON j.block_hash=p.parent_hash
             WHERE p.block_hash=$1",
        )
        .bind(hash)
        .fetch_one(&mut *tx)
        .await?;
        if blocked {
            // A parent was queued after selection. Its completion will make
            // this job runnable again without spending a retry.
            tx.rollback().await?;
            return Ok(PublishOutcome::Blocked);
        }
        let ids = deploys
            .iter()
            .map(|d| required(d, "sig"))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            ids.iter()
                .copied()
                .eq(reports.iter().map(|r| r.id.as_str())),
            "replay identity changed"
        );
        let mut transfers = 0;
        if !ids.is_empty() {
            let existing: Vec<(String, String)> = sqlx::query_as(
                "SELECT deploy_id,block_hash FROM deployments WHERE deploy_id=ANY($1)
                 ORDER BY deploy_id FOR UPDATE",
            )
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await?;
            ensure!(
                existing.len() == ids.len(),
                "missing deployment during replay"
            );
            let owned = existing
                .into_iter()
                .filter(|(_, owner)| owner == hash)
                .map(|(id, _)| id)
                .collect();
            transfers = lifecycle::reconcile(
                &mut tx,
                BlockRef {
                    hash,
                    height,
                    time,
                    decimals,
                },
                deploys,
                reports,
                Some(&owned),
            )
            .await?;
        }
        if parents >= 2 {
            lifecycle::merge_aliases(&mut tx, hash).await?;
        }
        if transfers > 0 {
            intents::reconcile_buckets(&mut tx, &[json!({"ts":time})]).await?;
        }
        sqlx::query("DELETE FROM transfer_replay_jobs WHERE block_hash=$1")
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(PublishOutcome::Published(transfers))
    }
}
