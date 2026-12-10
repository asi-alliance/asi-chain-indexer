use super::*;

impl Store {
    /// Replay one already indexed block without changing the owner of a deploy
    /// that was included on multiple branches, or advancing the sync cursor.
    pub async fn repair_block(
        &self,
        block: &Value,
        trace: Option<&[u8]>,
        allowed: &HashSet<String>,
    ) -> Result<()> {
        let info = &block["blockInfo"];
        let hash = required(info, "blockHash")?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 14852))")
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        let (height,time,decimals):(i64,i64,i32)=sqlx::query_as("SELECT block_number,timestamp,token_decimals FROM blocks WHERE block_hash=$1 FOR UPDATE")
            .bind(hash).fetch_optional(&mut *tx).await?.context("repair requires an indexed block")?;
        ensure!(
            Some(height) == number(&info["blockNumber"])
                && Some(time) == number(&info["timestamp"]),
            "replay block identity differs from stored block"
        );
        let deploys = items(block, "deploys")?;
        let ids = deploys
            .iter()
            .map(|d| required(d, "sig"))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            ids.iter().copied().collect::<HashSet<_>>().len() == ids.len(),
            "duplicate repair deployment"
        );
        if let Some(count) = info.get("deployCount") {
            ensure!(
                count.as_u64() == Some(ids.len() as u64),
                "incomplete deployment list for repair"
            )
        }
        let omitted:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM deployments WHERE block_hash=$1 AND deploy_id<>ALL($2) AND coalesce(deployment_type,'') NOT IN ('genesis_bond','genesis_mint'))")
            .bind(hash).bind(&ids).fetch_one(&mut *tx).await?;
        ensure!(!omitted, "stored deployment missing from repair block");
        if height == 0 {
            sqlx::query("DELETE FROM transfers WHERE block_hash=$1")
                .bind(hash)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM deployments WHERE block_hash=$1 AND deployment_type IN ('genesis_mint','genesis_bond')").bind(hash).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM balance_states WHERE block_hash=$1")
                .bind(hash)
                .execute(&mut *tx)
                .await?;
            genesis::store(
                &mut tx,
                hash,
                time,
                decimals,
                deploys,
                items(info, "bonds")?,
            )
            .await?;
        } else {
            let parents = parent_list(info)?;
            let recorded: Vec<String> = sqlx::query_scalar(
                "SELECT parent_hash FROM block_parents WHERE block_hash=$1 ORDER BY parent_index",
            )
            .bind(hash)
            .fetch_all(&mut *tx)
            .await?;
            ensure!(
                parents == recorded,
                "replay DAG parent edges differ from stored block"
            );
            ensure!(
                find_missing(&mut tx, &parents, height, self.start_height, allowed)
                    .await?
                    .is_empty(),
                "missing repair ancestor"
            );
            if !ids.is_empty() {
                let reports = crate::trace::decode(
                    trace.context("missing native replay report for repair")?,
                    hash,
                    &ids,
                )?;
                let existing: Vec<(String, String)> = sqlx::query_as(
                    "SELECT deploy_id,block_hash FROM deployments WHERE deploy_id=ANY($1)",
                )
                .bind(&ids)
                .fetch_all(&mut *tx)
                .await?;
                ensure!(
                    existing.len() == ids.len(),
                    "missing deployment during transfer repair"
                );
                let owned = existing
                    .into_iter()
                    .filter(|(_, owner)| owner == hash)
                    .map(|(id, _)| id)
                    .collect();
                lifecycle::reconcile(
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
            } else {
                let recorded:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM native_transfer_calls WHERE block_hash=$1) OR EXISTS(SELECT FROM native_transfer_results WHERE block_hash=$1)").bind(hash).fetch_one(&mut *tx).await?;
                ensure!(!recorded, "empty block has existing native observations");
            }
            if parents.len() >= 2 {
                lifecycle::merge_aliases(&mut tx, hash).await?
            }
        }
        tx.commit().await?;
        Ok(())
    }
}
