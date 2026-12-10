use super::*;
use sqlx::Row;

pub(super) async fn block_bonds(
    db: &mut PgConnection,
    hash: &str,
    height: i64,
    decimals: i32,
    bonds: &[Value],
) -> Result<()> {
    if bonds.is_empty() {
        return Ok(());
    }
    for b in bonds {
        required(b, "validator")?;
        raw_amount(&b["stake"])?;
    }
    sqlx::query("INSERT INTO validators(public_key,name,total_stake,token_decimals,status,first_seen_block,last_seen_block) SELECT validator,left(validator,20)||'...',stake,$2,'bonded',$3,$3 FROM jsonb_to_recordset($1) r(validator text,stake numeric) ON CONFLICT(public_key) DO UPDATE SET total_stake=CASE WHEN validators.token_decimals=excluded.token_decimals THEN greatest(validators.total_stake,excluded.total_stake) ELSE excluded.total_stake END,token_decimals=excluded.token_decimals,last_seen_block=excluded.last_seen_block")
        .bind(sqlx::types::Json(bonds)).bind(decimals).bind(height).execute(&mut *db).await?;
    sqlx::query("INSERT INTO validator_bonds(block_hash,block_number,validator_public_key,stake,token_decimals) SELECT $2,$3,validator,stake,$4 FROM jsonb_to_recordset($1) r(validator text,stake numeric)")
        .bind(sqlx::types::Json(bonds)).bind(hash).bind(height).bind(decimals).execute(&mut *db).await?;
    Ok(())
}
impl Store {
    pub async fn verify_main_chain(
        &self,
        canonical: &[Value],
        height: i64,
    ) -> Result<Vec<(i64, String)>> {
        let canonical = canonical
            .iter()
            .filter_map(|b| {
                let h = number(&b["blockNumber"])?;
                let hash = b["blockHash"].as_str()?;
                (h <= height && !hash.is_empty()).then_some((h, hash))
            })
            .collect::<Vec<_>>();
        let heights = canonical.iter().map(|(h, _)| *h).collect::<Vec<_>>();
        let rows =
            sqlx::query("SELECT block_number,block_hash FROM blocks WHERE block_number=ANY($1)")
                .bind(heights)
                .fetch_all(&self.pool)
                .await?;
        let mut stored = HashMap::<i64, HashSet<String>>::new();
        for row in rows {
            stored
                .entry(row.try_get("block_number")?)
                .or_default()
                .insert(row.try_get("block_hash")?);
        }
        let mut mismatches = canonical
            .into_iter()
            .filter(|(h, hash)| stored.get(h).is_some_and(|s| !s.contains(*hash)))
            .map(|(h, hash)| (h, hash.to_owned()))
            .collect::<Vec<_>>();
        mismatches.sort_unstable();
        Ok(mismatches)
    }
    pub async fn refresh_validators(
        &self,
        bonds: &[Value],
        active: Option<&[Value]>,
        height: i64,
    ) -> Result<()> {
        if bonds.is_empty() {
            return Ok(());
        }
        let mut keys = vec![];
        for b in bonds {
            keys.push(required(b, "validator")?);
            raw_amount(&b["stake"])?;
        }
        let active_keys = active
            .map(|members| {
                members
                    .iter()
                    .map(|v| required(v, "validator"))
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO validators(public_key,name,total_stake,token_decimals,first_seen_block,last_seen_block,status) SELECT validator,validator,stake,$2,$3,$3,CASE WHEN validator=ANY($4::text[]) THEN 'active' ELSE 'bonded' END FROM jsonb_to_recordset($1) r(validator text,stake numeric) ON CONFLICT(public_key) DO UPDATE SET total_stake=excluded.total_stake,token_decimals=excluded.token_decimals,last_seen_block=excluded.last_seen_block,status=CASE WHEN $4 IS NOT NULL OR validators.status='inactive' THEN excluded.status ELSE validators.status END,updated_at=now()")
            .bind(sqlx::types::Json(bonds)).bind(self.decimals).bind(height).bind(active_keys).execute(&mut *tx).await?;
        sqlx::query("UPDATE validators SET status='inactive',updated_at=now() WHERE public_key<>ALL($1) AND status IS DISTINCT FROM 'inactive'").bind(keys).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn record_epoch(&self, epoch: &Value, height: i64, active_count: i32) -> Result<()> {
        let (Some(n), Some(left)) = (
            number(&epoch["current_epoch"]),
            number(&epoch["blocks_until_next_epoch"]),
        ) else {
            return Ok(());
        };
        let length = number(&epoch["epoch_length"]).unwrap_or(10000);
        let quarantine = i32::try_from(number(&epoch["quarantine_length"]).unwrap_or(50000))?;
        let start = height
            .checked_sub(length)
            .and_then(|v| v.checked_add(left))
            .context("epoch height overflow")?;
        let end = start
            .checked_add(length)
            .and_then(|v| v.checked_sub(1))
            .context("epoch height overflow")?;
        sqlx::query("INSERT INTO epoch_transitions(epoch_number,start_block,end_block,active_validators,quarantine_length) VALUES ($1,$2,$3,$4,$5) ON CONFLICT(epoch_number) DO NOTHING")
            .bind(n).bind(start).bind(end).bind(active_count).bind(quarantine).execute(&self.pool).await?;
        Ok(())
    }
    pub async fn record_network_stats(&self, consensus: &Value, height: i64) -> Result<()> {
        sqlx::query("INSERT INTO network_stats(block_number,total_validators,active_validators,validators_in_quarantine,consensus_participation,consensus_status) SELECT coalesce((v->>'current_block')::bigint,$2),coalesce((v->>'total_bonded_validators')::int,0),coalesce((v->>'active_validators')::int,0),coalesce((v->>'validators_in_quarantine')::int,0),coalesce((v->>'participation_rate')::numeric,0),coalesce(v->>'status','unknown') FROM (SELECT $1::jsonb AS v) d")
            .bind(consensus).bind(height).execute(&self.pool).await?;
        Ok(())
    }
    pub async fn replace_pending(&self, deploys: &[Value], status: &str) -> Result<()> {
        let status_json: Value = serde_json::from_str(status)?;
        let total = number(&status_json["total_available"]).context("missing pending total")?;
        let ids = deploys
            .iter()
            .map(|v| required(v, "sig"))
            .collect::<Result<Vec<_>>>()?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(14852,1)")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM pending_deploys WHERE sig<>ALL($1)")
            .bind(ids)
            .execute(&mut *tx)
            .await?;
        let mut addresses = HashMap::new();
        for chunk in deploys.chunks(512) {
            let mut rows = vec![];
            for d in chunk {
                let pk = d["deployer"].as_str().unwrap_or("");
                let addr = addresses.entry(pk).or_insert_with(|| asi_address(pk));
                let price = raw_amount(d.get("phloPrice").unwrap_or(&json!(1)))?;
                rows.push(json!({"sig":required(d,"sig")?,"pk":pk,"addr":addr,"term":d["term"].as_str().unwrap_or(""),"ts":number(&d["timestamp"]).unwrap_or(0),"price":price,"lim":number(&d["phloLimit"]).unwrap_or(1000000),"valid":number(&d["validAfterBlockNumber"]),"shard":d["shardId"],"alg":d["sigAlgorithm"].as_str().unwrap_or("secp256k1"),"lang":d["language"],"expires":number(&d["expirationTimestamp"]).filter(|v|*v!=0),"rejected":d["isRejected"].as_bool().unwrap_or(false)}));
            }
            sqlx::query("INSERT INTO pending_deploys(sig,deployer,deployer_address,term,timestamp,phlo_price,phlo_limit,valid_after_block_number,shard_id,sig_algorithm,language,expiration_timestamp,is_rejected) SELECT sig,pk,addr,term,ts,price,lim,valid,shard,alg,lang,expires,rejected FROM jsonb_to_recordset($1) r(sig text,pk text,addr text,term text,ts bigint,price numeric,lim bigint,valid bigint,shard text,alg text,lang text,expires bigint,rejected bool) ON CONFLICT(sig) DO UPDATE SET is_rejected=excluded.is_rejected WHERE pending_deploys.is_rejected IS DISTINCT FROM excluded.is_rejected")
                .bind(sqlx::types::Json(rows)).execute(&mut *tx).await?;
        }
        write_state(
            &mut tx,
            "pending_deploys_total_available",
            &total.to_string(),
        )
        .await?;
        write_state(&mut tx, "pending_deploys_status", status).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn clear_pending(&self) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(14852,1)")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM pending_deploys")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM indexer_state WHERE key IN ('pending_deploys_status','pending_deploys_total_available')").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}
