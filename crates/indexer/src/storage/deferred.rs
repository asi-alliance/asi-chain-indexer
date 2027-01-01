//! Durable handoff between the ordered block writer and native transfer replay.
use super::*;
use crate::trace::DeployEvents;

pub(super) async fn enqueue(
    db: &mut PgConnection,
    hash: &str,
    height: i64,
    deploys: &[Value],
    ids: &[&str],
) -> Result<()> {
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
            AND NOT EXISTS (SELECT FROM block_parents p
                JOIN transfer_replay_jobs parent ON parent.block_hash=p.parent_hash
                WHERE p.block_hash=j.block_hash)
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
    ) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 14852))")
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        let (height, time, decimals, version): (i64, i64, i32, Option<i32>) = sqlx::query_as(
            "SELECT b.block_number,b.timestamp,b.token_decimals,b.version
             FROM transfer_replay_jobs j JOIN blocks b USING(block_hash,block_number)
             WHERE j.block_hash=$1 AND j.state='pending' AND j.deploys=$2 FOR UPDATE OF j",
        )
        .bind(hash)
        .bind(sqlx::types::Json(deploys))
        .fetch_one(&mut *tx)
        .await?;
        self.require_profile(version.map(i64::from))?;
        let (parents, blocked): (i64, bool) = sqlx::query_as(
            "SELECT count(*), count(j.block_hash)>0
             FROM block_parents p LEFT JOIN transfer_replay_jobs j ON j.block_hash=p.parent_hash
             WHERE p.block_hash=$1",
        )
        .bind(hash)
        .fetch_one(&mut *tx)
        .await?;
        ensure!(!blocked, "ancestor replay incomplete");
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
                self.profile,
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
        Ok(transfers)
    }
}
