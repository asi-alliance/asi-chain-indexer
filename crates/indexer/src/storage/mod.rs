mod classify;
mod deferred;
mod genesis;
mod intents;
mod lifecycle;
mod maintenance;
mod repair;
#[cfg(test)]
mod tests;
pub use classify::{asi_address, valid_vault_address};

use crate::{metrics::Metrics, trace::DeployEvents};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, Postgres, pool::PoolConnection};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Instant,
};

#[derive(Clone)]
pub struct Store {
    pub pool: PgPool,
    pub decimals: i32,
    pub start_height: i64,
    extract: bool,
    profile: crate::node::Profile,
    pub(crate) replay_wake: Option<std::sync::Arc<tokio::sync::Notify>>,
    metrics: Arc<Metrics>,
}
#[derive(Default, Debug)]
pub struct IndexOutcome {
    pub inserted: bool,
    pub deploys: u64,
    pub transfers: u64,
}
#[derive(Debug)]
pub struct MissingParents(pub Vec<String>);
impl std::fmt::Display for MissingParents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "missing parent hashes: {:?}", self.0)
    }
}
impl std::error::Error for MissingParents {}
#[derive(Clone, Copy)]
struct BlockRef<'a> {
    hash: &'a str,
    height: i64,
    time: i64,
    decimals: i32,
}

fn required<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {k}"))
}
fn number(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}
fn items<'a>(v: &'a Value, k: &str) -> Result<&'a [Value]> {
    match v.get(k) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(rows)) => Ok(rows),
        _ => anyhow::bail!("invalid {k} array"),
    }
}
const MAX_UINT: &str =
    "115792089237316195423570985008687907853269984665640564039457584007913129639935";
fn unsigned(s: &str) -> Result<&str> {
    ensure!(
        !s.is_empty()
            && s.bytes().all(|b| b.is_ascii_digit())
            && (!s.starts_with('0') || s == "0")
            && (s.len() < MAX_UINT.len() || (s.len() == MAX_UINT.len() && s <= MAX_UINT)),
        "invalid uint256 amount"
    );
    Ok(s)
}
fn raw_amount(v: &Value) -> Result<String> {
    let s = v
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string());
    unsigned(&s)?;
    Ok(s)
}
fn human(raw: &str, decimals: i32) -> Result<String> {
    ensure!((0..=77).contains(&decimals), "invalid token precision");
    unsigned(raw)?;
    if decimals == 0 {
        return Ok(raw.to_owned());
    }
    let mut s = format!("{raw:0>width$}", width = (decimals + 1) as usize);
    s.insert(s.len() - decimals as usize, '.');
    Ok(s)
}
fn integer_json(v: &mut Value) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(integer_json),
        Value::Object(o) => o.values_mut().for_each(integer_json),
        Value::Number(n) => {
            let s = n.to_string();
            if !s.contains(['.', 'e', 'E']) {
                *v = Value::String(s)
            }
        }
        _ => {}
    }
}

fn deploy_ids(deploys: &[Value]) -> Result<Vec<&str>> {
    let ids = deploys
        .iter()
        .map(|v| required(v, "sig"))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        ids.iter().copied().collect::<HashSet<_>>().len() == ids.len(),
        "duplicate block deploy ID"
    );
    Ok(ids)
}

fn parent_list(info: &Value) -> Result<Vec<String>> {
    items(info, "parentsHashList")?
        .iter()
        .map(|p| {
            p.as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .context("invalid parent hash")
        })
        .collect()
}
async fn find_missing(
    db: &mut PgConnection,
    parents: &[String],
    height: i64,
    start: i64,
    allowed: &HashSet<String>,
) -> Result<Vec<String>> {
    if height <= start || parents.is_empty() {
        return Ok(vec![]);
    }
    let known:Vec<String>=sqlx::query_scalar("SELECT block_hash FROM blocks WHERE block_hash=ANY($1) UNION SELECT p.parent_hash FROM block_parents p JOIN blocks b USING(block_hash) WHERE p.parent_hash=ANY($1) AND $2>0 AND b.block_number<=$2")
        .bind(parents).bind(start).fetch_all(db).await?;
    let mut seen: HashSet<_> = known.iter().chain(allowed).map(String::as_str).collect();
    Ok(parents
        .iter()
        .filter(|p| seen.insert(p.as_str()))
        .cloned()
        .collect())
}
async fn write_state(db: &mut PgConnection, key: &str, value: &str) -> Result<()> {
    sqlx::query("INSERT INTO indexer_state(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=now()")
        .bind(key).bind(value).execute(db).await?;
    Ok(())
}

// On insert, refresh_block_height() takes this lock before a deploy can
// move from an older block. Take it before locking that row too, or the
// AFTER UPDATE trigger can deadlock with the move.
async fn lock_block_heights(db: &mut PgConnection) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(982451653)")
        .execute(db)
        .await?;
    Ok(())
}

impl Store {
    pub fn new(pool: PgPool, decimals: i32, start_height: i64, metrics: Arc<Metrics>) -> Self {
        Self {
            pool,
            decimals,
            start_height,
            extract: true,
            profile: crate::node::Profile::Uint256,
            replay_wake: None,
            metrics,
        }
    }
    pub fn with_profile(mut self, profile: crate::node::Profile) -> Self {
        self.profile = profile;
        self
    }
    // The uint256 and canary wire formats overlap. Decoding a Protocol 7
    // block under uint256 would silently discard wallet events.
    pub(crate) fn require_profile(&self, version: Option<i64>) -> Result<()> {
        ensure!(
            version != Some(7) || self.profile == crate::node::Profile::CaCanary,
            "Protocol 7 requires NODE_PROTOCOL_PROFILE=ca-canary"
        );
        Ok(())
    }

    pub(crate) async fn check_stored_profile(&self) -> Result<()> {
        if self.profile != crate::node::Profile::CaCanary {
            let last: Option<i32> =
                sqlx::query_scalar("SELECT version FROM blocks ORDER BY block_number DESC LIMIT 1")
                    .fetch_optional(&self.pool)
                    .await?
                    .flatten();
            self.require_profile(last.map(i64::from))?;
        }
        Ok(())
    }

    // Consume the response so only compact observations survive into the pool wait.
    pub(crate) fn decode_trace(
        &self,
        trace: Vec<u8>,
        hash: &str,
        ids: &[&str],
    ) -> Result<Vec<DeployEvents>> {
        let start = Instant::now();
        let events = crate::trace::decode(self.profile, &trace, hash, ids);
        self.metrics
            .trace_decode(start.elapsed().as_secs_f64(), events.is_err());
        events
    }
    async fn block_connection(&self) -> Result<PoolConnection<Postgres>> {
        let _wait = self.metrics.time_stage("pool_wait");
        Ok(self.pool.acquire().await?)
    }
    pub fn with_transfer_extraction(mut self, enabled: bool) -> Self {
        self.extract = enabled;
        self
    }
    pub fn with_replay_queue(mut self, enabled: bool) -> Self {
        self.replay_wake = enabled.then(Default::default);
        self
    }
    pub async fn state(&self, key: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT value FROM indexer_state WHERE key=$1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?,
        )
    }
    pub async fn set_state(&self, key: &str, value: &str) -> Result<()> {
        write_state(&mut *self.pool.acquire().await?, key, value).await
    }
    pub async fn cursor(&self) -> Result<Option<i64>> {
        self.state("last_indexed_block")
            .await?
            .map(|v| v.parse().context("invalid cursor"))
            .transpose()
    }
    pub async fn advance_cursor(&self, height: i64) -> Result<()> {
        sqlx::query("INSERT INTO indexer_state(key,value) VALUES ('last_indexed_block',$1::bigint::text) ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=now() WHERE indexer_state.value::bigint < $1")
            .bind(height).execute(&self.pool).await?;
        Ok(())
    }
    pub async fn has_block(&self, hash: &str) -> Result<bool> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM blocks WHERE block_hash=$1)")
                .bind(hash)
                .fetch_one(&self.pool)
                .await?,
        )
    }
    pub async fn set_finalized(&self, hashes: &[String]) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        lock_block_heights(&mut tx).await?;
        let changed = sqlx::query("UPDATE blocks SET finalization_status='finalized' WHERE block_hash=ANY($1) AND finalization_status='unfinalized'")
            .bind(hashes).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(changed.rows_affected())
    }
    pub async fn missing_parents(
        &self,
        block: &Value,
        allowed: &HashSet<String>,
    ) -> Result<Vec<String>> {
        let info = block.get("blockInfo").unwrap_or(block);
        find_missing(
            &mut *self.pool.acquire().await?,
            &parent_list(info)?,
            number(&info["blockNumber"]).context("missing block height")?,
            self.start_height,
            allowed,
        )
        .await
    }
    pub async fn index_block(
        &self,
        block: &Value,
        trace: Option<Vec<u8>>,
        allowed: &HashSet<String>,
    ) -> Result<IndexOutcome> {
        let info = &block["blockInfo"];
        let hash = required(info, "blockHash")?;
        self.require_profile(number(&info["version"]))?;
        let height = number(&info["blockNumber"]).context("missing block height")?;
        ensure!(
            height >= 0 && (0..=77).contains(&self.decimals),
            "invalid height or precision"
        );
        let timestamp = number(&info["timestamp"]).unwrap_or(0);
        let finalized = info["isFinalized"].as_bool() == Some(true);
        let size = number(&info["blockSize"]);
        let deploys = items(block, "deploys")?;
        let ids = deploy_ids(deploys)?;
        let needs_replay =
            self.extract && self.replay_wake.is_none() && height > 0 && !deploys.is_empty();
        // The reader omits reports for known hashes. Only the locked check below
        // can authorize a metadata-only update without a required report.
        let events = if needs_replay {
            trace
                .map(|body| self.decode_trace(body, hash, &ids))
                .transpose()?
        } else {
            None
        };

        let _write = self.metrics.time_stage("write");
        let mut connection = self.block_connection().await?;
        let _transaction = self.metrics.time_stage("transaction");
        let mut tx = connection.begin().await?;
        // Serialize competing writers of the same block before reading or writing its projections.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 14852))")
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM blocks WHERE block_hash=$1)")
            .bind(hash)
            .fetch_one(&mut *tx)
            .await?
        {
            lock_block_heights(&mut tx).await?;
            sqlx::query("UPDATE blocks SET finalization_status=CASE WHEN $2 THEN 'finalized' ELSE finalization_status END,block_size=coalesce(block_size,$3) WHERE block_hash=$1 AND (($2 AND finalization_status<>'finalized') OR (block_size IS NULL AND $3 IS NOT NULL))")
                .bind(hash).bind(finalized).bind(size).execute(&mut *tx).await?;
            tx.commit().await?;
            return Ok(IndexOutcome::default());
        }
        ensure!(
            !needs_replay || events.is_some(),
            "missing native replay report"
        );
        let parents = parent_list(info)?;
        let missing = find_missing(&mut tx, &parents, height, self.start_height, allowed).await?;
        if !missing.is_empty() {
            return Err(MissingParents(missing).into());
        }
        let mut bonds = json!(items(info, "bonds")?);
        integer_json(&mut bonds);
        let justifications = items(info, "justifications")?;
        let status = if finalized {
            "finalized"
        } else {
            "unfinalized"
        };
        sqlx::query(r"INSERT INTO blocks(block_hash,block_number,timestamp,proposer,state_hash,state_root_hash,finalization_status,bonds_map,seq_num,sig,sig_algorithm,shard_id,extra_bytes,version,fault_tolerance,block_size,pre_state_hash,justifications,token_decimals)
            SELECT $2,$3,$4,coalesce(i->>'sender',''),coalesce(i->>'postStateHash',''),coalesce(i->>'postStateHash',''),$5,$6,(i->>'seqNum')::integer,i->>'sig',i->>'sigAlgorithm',i->>'shardId',i->>'extraBytes',(i->>'version')::integer,coalesce((i->>'faultTolerance')::numeric,0),$7,i->>'preStateHash',$8,$9 FROM (SELECT $1::jsonb AS i) b")
            .bind(info).bind(hash).bind(height).bind(timestamp).bind(status).bind(&bonds).bind(size).bind(sqlx::types::Json(justifications)).bind(self.decimals).execute(&mut *tx).await?;
        if !parents.is_empty() {
            sqlx::query("INSERT INTO block_parents(block_hash,parent_hash,parent_index) SELECT $1,parent,idx-1 FROM unnest($2::text[]) WITH ORDINALITY p(parent,idx) ON CONFLICT DO NOTHING").bind(hash).bind(&parents).execute(&mut *tx).await?;
        }
        maintenance::block_bonds(&mut tx, hash, height, self.decimals, items(info, "bonds")?)
            .await?;
        if self.replay_wake.is_some() && ids.len() > 1 {
            // Replay locks canonical owners in this order as well.
            sqlx::query("SELECT deploy_id FROM deployments WHERE deploy_id=ANY($1) ORDER BY deploy_id FOR UPDATE")
                .bind(&ids).execute(&mut *tx).await?;
        }
        if height > 0
            && (height <= self.start_height || parents.iter().any(|id| allowed.contains(id)))
        {
            // Neither a skipped prefix nor a missing parent's height is known
            // to have a complete transfer history.
            crate::replay::mark_gap(&mut *tx, "transfer_gap_from", 0).await?;
        }
        if !self.extract && height > 0 && (!ids.is_empty() || parents.len() >= 2) {
            crate::replay::mark_gap(&mut *tx, "transfer_unverified_from", height).await?;
        }
        let ordering_only = height > 0 && number(&info["version"]) == Some(7);
        store_deploys(&mut tx, hash, height, timestamp, deploys, ordering_only).await?;
        let mut transfers = 0;
        if let Some(events) = events {
            transfers = lifecycle::reconcile(
                &mut tx,
                BlockRef {
                    hash,
                    height,
                    time: timestamp,
                    decimals: self.decimals,
                },
                deploys,
                events,
                None,
                self.profile,
            )
            .await?;
        }
        if height == 0 {
            transfers = genesis::store(
                &mut tx,
                hash,
                timestamp,
                self.decimals,
                deploys,
                info,
                false,
            )
            .await?
        } else if self.replay_wake.is_some() {
            deferred::enqueue(&mut tx, hash, height, deploys, &ids).await?;
        } else if self.extract && parents.len() >= 2 {
            lifecycle::merge_aliases(&mut tx, hash).await?
        }
        if !self.extract {
            transfers +=
                intents::store_terms(&mut tx, hash, height, timestamp, deploys, self.decimals)
                    .await?;
        }
        if !justifications.is_empty() {
            sqlx::query("INSERT INTO block_validators(block_hash,validator_public_key) SELECT $1,j->>'validator' FROM jsonb_array_elements($2) j WHERE j->>'validator'<>'' ON CONFLICT DO NOTHING").bind(hash).bind(sqlx::types::Json(justifications)).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        if let Some(wake) = &self.replay_wake {
            wake.notify_one();
        }
        Ok(IndexOutcome {
            inserted: true,
            deploys: deploys.len() as u64,
            transfers,
        })
    }
}
async fn store_deploys(
    db: &mut PgConnection,
    hash: &str,
    height: i64,
    time: i64,
    deploys: &[Value],
    ordering_only: bool,
) -> Result<()> {
    let mut addresses = HashMap::<&str, String>::new();
    for chunk in deploys.chunks(512) {
        let mut rows = Vec::with_capacity(chunk.len());
        for d in chunk {
            let term = d["term"].as_str().unwrap_or("");
            let (family, action) = classify::classify(term);
            let pk = d["deployer"]
                .as_str()
                .or(d["sender"].as_str())
                .unwrap_or("");
            let address = addresses.entry(pk).or_insert_with(|| asi_address(pk));
            let price = raw_amount(d.get("phloPrice").unwrap_or(&json!(1)))?;
            // A Protocol 7 ordering block can contain a placeholder zero.
            // Neither phloLimit nor an execution receipt establishes the final charge.
            let reported = number(&d["cost"]).unwrap_or(0);
            let cost = (!ordering_only || reported != 0).then_some(reported);
            rows.push(json!({"sig":required(d,"sig")?,"pk":pk,"address":address,"term":term,"ts":number(&d["timestamp"]).unwrap_or(time),"alg":d["sigAlgorithm"].as_str().unwrap_or("secp256k1"),"price":price,"lim":number(&d["phloLimit"]).unwrap_or(1000000),"cost":cost,"after":number(&d["validAfterBlockNumber"]),"error":d["systemDeployError"].as_str().filter(|s|!s.is_empty()),"errored":d["errored"].as_bool().unwrap_or(false),"family":family,"action":action,"status":d["status"].as_str().unwrap_or("included")}));
        }
        sqlx::query(r#"INSERT INTO deployments(deploy_id,block_hash,block_number,deployer,deployer_address,term,timestamp,sig,sig_algorithm,phlo_price,phlo_limit,phlo_cost,valid_after_block_number,errored,error_message,deployment_type,deployment_action,status)
            SELECT sig,$2,$3,pk,address,term,ts,sig,alg,price,lim,cost,"after",errored OR error IS NOT NULL,error,family,action,status FROM jsonb_to_recordset($1) AS r(sig text,pk text,address text,term text,ts bigint,alg text,price numeric,lim bigint,cost bigint,"after" bigint,error text,errored bool,family text,action text,status text)
            ON CONFLICT(deploy_id) DO UPDATE SET (block_hash,block_number,deployer,deployer_address,term,timestamp,sig_algorithm,phlo_price,phlo_limit,phlo_cost,valid_after_block_number,errored,error_message,deployment_type,deployment_action,status)=(excluded.block_hash,excluded.block_number,excluded.deployer,excluded.deployer_address,excluded.term,excluded.timestamp,excluded.sig_algorithm,excluded.phlo_price,excluded.phlo_limit,excluded.phlo_cost,excluded.valid_after_block_number,excluded.errored,excluded.error_message,excluded.deployment_type,excluded.deployment_action,excluded.status)"#)
            .bind(sqlx::types::Json(rows)).bind(hash).bind(height).execute(&mut *db).await?;
    }
    Ok(())
}
