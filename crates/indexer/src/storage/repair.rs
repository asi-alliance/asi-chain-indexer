use super::*;

pub(super) async fn prepare_movements(db: &mut PgConnection) -> Result<()> {
    // Each pooled PostgreSQL session has its own staging table. Each transaction
    // starts with an empty set, including after a cancelled or failed repair.
    sqlx::query(
        "CREATE TEMP TABLE IF NOT EXISTS indexer_repair_movements (
        deploy text NOT NULL, idx integer NOT NULL, result text UNIQUE,
        src text NOT NULL, pk text, dst text NOT NULL, raw numeric NOT NULL,
        scaled numeric NOT NULL, decimals integer NOT NULL, status text NOT NULL,
        existing_id bigint UNIQUE, PRIMARY KEY(deploy,idx)
    ) ON COMMIT DELETE ROWS",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn apply_movements(
    db: &mut PgConnection,
    block: BlockRef<'_>,
    owned: Option<&HashSet<String>>,
) -> Result<()> {
    if let Some(owned) = owned {
        sqlx::query(
            "UPDATE pg_temp.indexer_repair_movements w SET existing_id=t.id
            FROM transfers t WHERE t.native_result_id=w.result",
        )
        .execute(&mut *db)
        .await?;
        let ids = owned.iter().map(String::as_str).collect::<Vec<_>>();
        sqlx::query("DELETE FROM transfers t WHERE t.deploy_id=ANY($1)
            AND NOT EXISTS(SELECT FROM pg_temp.indexer_repair_movements w WHERE w.existing_id=t.id)")
            .bind(ids).execute(&mut *db).await?;
    } else {
        // A genesis mint or bond has one movement per synthetic deploy. Its
        // signed replay result is absent, including on pre-event-index ledgers.
        sqlx::query(
            "UPDATE pg_temp.indexer_repair_movements w SET existing_id=(
            SELECT t.id FROM transfers t WHERE t.block_hash=$1 AND t.deploy_id=w.deploy
            ORDER BY (t.event_index IS NOT DISTINCT FROM w.idx) DESC, t.id LIMIT 1)",
        )
        .bind(block.hash)
        .execute(&mut *db)
        .await?;
        sqlx::query(
            "DELETE FROM transfers t WHERE t.block_hash=$1 AND NOT EXISTS(
            SELECT FROM pg_temp.indexer_repair_movements w WHERE w.existing_id=t.id)",
        )
        .bind(block.hash)
        .execute(&mut *db)
        .await?;
    }
    // Release only changed event slots before remapping them. This also handles two
    // valid results whose stored event indices were accidentally transposed.
    sqlx::query(
        "UPDATE transfers t SET event_index=NULL FROM pg_temp.indexer_repair_movements w
        WHERE t.id=w.existing_id AND (t.deploy_id,t.event_index) IS DISTINCT FROM (w.deploy,w.idx)",
    )
    .execute(&mut *db)
    .await?;
    sqlx::query("UPDATE transfers t SET
        (deploy_id,block_hash,block_number,event_index,native_result_id,from_address,from_public_key,
         to_address,amount_dust,amount_asi,token_decimals,timestamp,status)=
        (w.deploy,$1,$2,w.idx,w.result,w.src,w.pk,w.dst,w.raw,w.scaled,w.decimals,$3,w.status)
        FROM pg_temp.indexer_repair_movements w WHERE t.id=w.existing_id AND
        (t.deploy_id,t.block_hash,t.block_number,t.event_index,t.native_result_id,t.from_address,
         t.from_public_key,t.to_address,t.amount_dust,t.amount_asi,t.token_decimals,t.timestamp,t.status)
        IS DISTINCT FROM (w.deploy,$1,$2,w.idx,w.result,w.src,w.pk,w.dst,w.raw,w.scaled,w.decimals,$3,w.status)")
        .bind(block.hash).bind(block.height).bind(block.time).execute(&mut *db).await?;
    sqlx::query("INSERT INTO transfers(deploy_id,block_hash,block_number,event_index,native_result_id,
        from_address,from_public_key,to_address,amount_dust,amount_asi,token_decimals,timestamp,status)
        SELECT deploy,$1,$2,idx,result,src,pk,dst,raw,scaled,decimals,$3,status
        FROM pg_temp.indexer_repair_movements WHERE existing_id IS NULL ORDER BY deploy,idx")
        .bind(block.hash).bind(block.height).bind(block.time).execute(&mut *db).await?;
    Ok(())
}

// A repaired allocation adds a synthetic deployment as well as a transfer.
// Both can predate the normal metrics lookback. Recount only existing rows.
async fn refresh_genesis_rollups(db: &mut PgConnection, time: i64) -> Result<()> {
    intents::reconcile_buckets(db, &[json!({"ts":time})]).await?;
    sqlx::query(
        "UPDATE network_metrics_buckets b SET deployments_count=(
            SELECT count(*) FROM deployments d
            WHERE d.timestamp >= floor(extract(epoch FROM b.bucket_start)*1000)::bigint
              AND d.timestamp < floor(extract(epoch FROM b.bucket_end)*1000)::bigint
        ) WHERE $1 >= floor(extract(epoch FROM b.bucket_start)*1000)::bigint
            AND $1 < floor(extract(epoch FROM b.bucket_end)*1000)::bigint",
    )
    .bind(time)
    .execute(&mut *db)
    .await?;
    // The TPS refresh deletes and reinserts rows without a session lock.
    sqlx::query("LOCK TABLE network_tps_seconds IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *db)
        .await?;
    sqlx::query(
        "UPDATE network_tps_seconds s SET deployments_count=(
            SELECT count(*) FROM deployments d
            WHERE d.timestamp >= floor(extract(epoch FROM s.second_start)*1000)::bigint
              AND d.timestamp < floor(extract(epoch FROM s.second_start)*1000)::bigint+1000
        ) WHERE s.second_start=date_trunc('second',to_timestamp($1::bigint / 1000.0))",
    )
    .bind(time)
    .execute(db)
    .await?;
    Ok(())
}

// The preflight read releases its connection before parsing. Only the repeated
// check after the advisory lock can authorize a write.
async fn repair_identity<'e>(
    db: impl sqlx::PgExecutor<'e>,
    hash: &str,
    info: &Value,
    lock: bool,
) -> Result<(i64, i64, i32, Vec<String>)> {
    let mut query = String::from(
        "SELECT block_number, timestamp, token_decimals,
            ARRAY(SELECT parent_hash FROM block_parents WHERE block_hash=$1 ORDER BY parent_index), version
         FROM blocks WHERE block_hash=$1",
    );
    if lock {
        query.push_str(" FOR UPDATE");
    }
    let row: (i64, i64, i32, Vec<String>, Option<i32>) = sqlx::query_as(&query)
        .bind(hash)
        .fetch_optional(db)
        .await?
        .context("repair requires an indexed block")?;
    ensure!(
        Some(row.0) == number(&info["blockNumber"]) && Some(row.1) == number(&info["timestamp"]),
        "replay block identity differs from stored block"
    );
    ensure!(
        (row.4 == Some(7)) == (number(&info["version"]) == Some(7)),
        "replay Protocol 7 version differs from stored block"
    );
    if row.0 != 0 || row.4 == Some(7) {
        ensure!(
            row.3 == parent_list(info)?,
            "replay DAG parent edges differ from stored block"
        );
    }
    Ok((row.0, row.1, row.2, row.3))
}

impl Store {
    /// Replay one already indexed block without changing the owner of a deploy
    /// that was included on multiple branches, or advancing the sync cursor.
    pub async fn repair_block(
        &self,
        block: &Value,
        trace: Option<Vec<u8>>,
        allowed: &HashSet<String>,
    ) -> Result<()> {
        self.repair_inner(block, trace, allowed, false).await
    }

    pub async fn backfill_ca_canary(&self, genesis: &Value) -> Result<()> {
        let info = &genesis["blockInfo"];
        ensure!(
            self.profile == crate::node::Profile::CaCanary
                && number(&info["blockNumber"]) == Some(0)
                && number(&info["version"]) == Some(7),
            "expected ca-canary Protocol 7 genesis"
        );
        self.repair_inner(genesis, None, &HashSet::new(), true)
            .await
    }

    async fn repair_inner(
        &self,
        block: &Value,
        trace: Option<Vec<u8>>,
        allowed: &HashSet<String>,
        backfill_canary: bool,
    ) -> Result<()> {
        let info = &block["blockInfo"];
        self.require_profile(number(&info["version"]))?;
        let hash = required(info, "blockHash")?;
        let reported_height = number(&info["blockNumber"]).context("missing block height")?;
        let deploys = items(block, "deploys")?;
        let ids = deploy_ids(deploys)?;
        if let Some(count) = info.get("deployCount") {
            ensure!(
                count.as_u64() == Some(ids.len() as u64),
                "incomplete deployment list for repair"
            )
        }
        let reports = if reported_height != 0 && !ids.is_empty() {
            repair_identity(&self.pool, hash, info, false).await?;
            Some(self.decode_trace(
                trace.context("missing native replay report for repair")?,
                hash,
                &ids,
            )?)
        } else {
            None
        };

        let mut connection = self.block_connection().await?;
        let _transaction = self.metrics.time_stage("transaction");
        let mut tx = connection.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 14852))")
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        let (height, time, decimals, parents) = repair_identity(&mut *tx, hash, info, true).await?;
        let omitted:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM deployments WHERE block_hash=$1 AND deploy_id<>ALL($2) AND coalesce(deployment_type,'') NOT IN ('genesis_bond','genesis_mint'))")
            .bind(hash).bind(&ids).fetch_one(&mut *tx).await?;
        ensure!(!omitted, "stored deployment missing from repair block");
        if height == 0 {
            genesis::store(&mut tx, hash, time, decimals, deploys, info, true).await?;
            if backfill_canary {
                sqlx::query(
                    "UPDATE deployments d SET phlo_cost=NULL FROM blocks b
                    WHERE d.block_hash=b.block_hash AND d.block_number=b.block_number
                    AND b.block_number>0 AND b.version=7 AND d.phlo_cost=0",
                )
                .execute(&mut *tx)
                .await?;
            }
            if number(&info["version"]) == Some(7) {
                refresh_genesis_rollups(&mut tx, time).await?;
            }
        } else {
            ensure!(
                find_missing(&mut tx, &parents, height, self.start_height, allowed)
                    .await?
                    .is_empty(),
                "missing repair ancestor"
            );
            if let Some(reports) = reports {
                let existing: Vec<(String, String)> = sqlx::query_as(
                    "SELECT deploy_id,block_hash FROM deployments WHERE deploy_id=ANY($1) ORDER BY deploy_id FOR UPDATE",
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
                    self.profile,
                )
                .await?;
            } else {
                let recorded:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM native_transfer_calls WHERE block_hash=$1) OR EXISTS(SELECT FROM native_transfer_results WHERE block_hash=$1)").bind(hash).fetch_one(&mut *tx).await?;
                ensure!(!recorded, "empty block has existing native observations");
            }
            if number(&info["version"]) == Some(7) {
                sqlx::query(
                    "UPDATE deployments SET phlo_cost=NULL WHERE block_hash=$1 AND phlo_cost=0",
                )
                .bind(hash)
                .execute(&mut *tx)
                .await?;
            }
            if parents.len() >= 2 {
                lifecycle::merge_aliases(&mut tx, hash).await?
            }
        }
        tx.commit().await?;
        Ok(())
    }
}
