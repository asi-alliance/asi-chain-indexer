use crate::{
    config::Config,
    coverage::Coverage,
    metrics::Metrics,
    node::{Availability, FinalizedDeploys, HeightPage, NodeClient, valid_hash},
    storage::Store,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures::{StreamExt, stream};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Instant,
};

type Frame = (String, i64, bool);
const INITIAL_HEIGHT: &str = "initial_history_height";
const PENDING_FINALIZED: &str = "pending_finalized_block";

#[derive(serde::Serialize, serde::Deserialize)]
struct FinalizedAnchor {
    height: i64,
    hash: String,
}

pub struct Sync {
    pub store: Store,
    pub node: NodeClient,
    pub metrics: Arc<Metrics>,
    pub cfg: Config,
    coverage: Coverage,
    boundary_saved: bool,
    observed_tip: Option<Value>,
    pending: Option<FinalizedAnchor>,
}
#[derive(Debug)]
pub struct StartUnavailable(String);
impl std::fmt::Display for StartUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for StartUnavailable {}

fn next_height(boundary: i64, cursor: i64, tip: i64) -> Option<i64> {
    let start = if cursor < 0 {
        boundary
    } else {
        cursor.checked_add(1)?
    };
    (start <= tip).then_some(start)
}

fn metadata_at(page: &HeightPage, requested: i64) -> Result<bool> {
    for info in &page.blocks {
        ensure!(
            height(info)? == requested,
            "unexpected height in boundary probe at {requested}"
        );
        hash(info)?;
    }
    for missing in page.pruned.iter().chain(&page.unavailable) {
        ensure!(
            missing.block_height == requested,
            "unexpected missing-body height in boundary probe at {requested}"
        );
    }
    Ok(!page.blocks.is_empty() || !page.pruned.is_empty() || !page.unavailable.is_empty())
}

// Successful singleton reads distinguish missing metadata from a failed range.
// A sparse DAG can have holes between probes, so only recommend an observed height.
async fn diagnose_start<F: Future<Output = Result<bool>>>(
    start: i64,
    tip: i64,
    mut metadata: impl FnMut(i64) -> F,
) -> Result<()> {
    if metadata(start).await? {
        return Ok(()); // The observer can now serve the requested start. Rescan normally.
    }
    ensure!(
        start < tip && metadata(tip).await?,
        "observer has not confirmed height coverage for START_FROM_BLOCK={start} or probe height {tip}; retrying"
    );
    let (mut absent, mut observed) = (start, tip);
    while observed - absent > 1 {
        let mid = absent + (observed - absent) / 2;
        if metadata(mid).await? {
            observed = mid;
        } else {
            absent = mid;
        }
    }
    Err(StartUnavailable(format!(
        "observer has no height metadata at START_FROM_BLOCK={start}; observed later metadata at height {observed}. Use an archive observer, or explicitly set START_FROM_BLOCK={observed} to accept partial history"
    )).into())
}

async fn saved_boundary(store: &Store, coverage: &Coverage) -> Result<Option<i64>> {
    if let Some(value) = store.state(INITIAL_HEIGHT).await? {
        let boundary = value
            .parse::<i64>()
            .context("invalid initial history height")?;
        ensure!(boundary >= 0, "negative initial history height");
        return Ok(Some(boundary));
    }
    // Databases populated by older writers have no explicit initial height.
    let cursor = store.cursor().await?.unwrap_or(-1);
    let earliest_block: Option<i64> = sqlx::query_scalar("SELECT min(block_number) FROM blocks")
        .fetch_one(&store.pool)
        .await?;
    let recovery: Option<Vec<Frame>> = store
        .state("ancestor_recovery_path")
        .await?
        .map(|s| serde_json::from_str(&s))
        .transpose()?;
    let root_height = recovery
        .as_ref()
        .and_then(|path| path.first())
        .and_then(|f| f.1.checked_sub(1));
    if cursor < 0 && earliest_block.is_none() && root_height.is_none() {
        return Ok(None);
    }
    // Coverage can include unprocessed *later* entries from a fetched page.
    // Only heights through the saved cursor establish an accepted pruned prefix.
    let pruned = coverage.first_pruned_height().filter(|h| *h <= cursor);
    let boundary = earliest_block
        .into_iter()
        .chain(pruned)
        .chain(root_height)
        .filter(|h| *h >= 0 && (cursor < 0 || *h <= cursor))
        .min()
        .unwrap_or(0);
    store
        .set_state(INITIAL_HEIGHT, &boundary.to_string())
        .await?;
    Ok(Some(boundary))
}
fn height(info: &Value) -> Result<i64> {
    info["blockNumber"]
        .as_i64()
        .filter(|v| *v >= 0)
        .context("missing or invalid blockNumber")
}
fn hash(info: &Value) -> Result<&str> {
    info["blockHash"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing blockHash")
}
fn validate_details(id: &str, block: &Value) -> Result<()> {
    let info = &block["blockInfo"];
    ensure!(
        hash(info)? == id,
        "observer returned the wrong hash for {id}"
    );
    height(info)?;
    let deploys = block["deploys"].as_array().context("missing deploy list")?;
    if let Some(count) = info.get("deployCount") {
        ensure!(
            count.as_u64() == Some(deploys.len() as u64),
            "incomplete deployment list for {id}"
        );
    }
    Ok(())
}

// Only an operator-verified observer contract can disambiguate proto3
// defaults. Shape checks alone cannot prove a zero count or finality.
fn complete_header(info: &Value) -> bool {
    let text = |s: &Value| s.as_str().is_some_and(|s| !s.is_empty());
    let digest = |v: &Value| v.as_str().is_some_and(valid_hash);
    let populated = |key: &str, valid: fn(&Value) -> bool| {
        info[key]
            .as_array()
            .is_some_and(|rows| !rows.is_empty() && rows.iter().all(valid))
    };
    info["blockNumber"].as_i64().is_some_and(|h| h > 0)
        && ["blockHash", "preStateHash", "postStateHash"]
            .iter()
            .all(|k| digest(&info[*k]))
        && ["sender", "sig", "sigAlgorithm", "shardId"]
            .iter()
            .all(|k| text(&info[*k]))
        && info["timestamp"].as_i64().is_some_and(|t| t > 0)
        && info["version"].as_i64().is_some_and(|v| v > 0)
        && info["seqNum"].as_i64().is_some_and(|v| v >= 0)
        && info["blockSize"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .is_some_and(|n| n > 0)
        && info["isFinalized"].is_boolean()
        && info["faultTolerance"].as_f64().is_some_and(f64::is_finite)
        && info["parentsHashList"].as_array().is_some_and(|parents| {
            !parents.is_empty()
                && !parents.contains(&info["blockHash"])
                && parents.iter().all(digest)
        })
        && populated("bonds", |b| {
            b["validator"].as_str().is_some_and(|s| !s.is_empty()) && b["stake"].is_number()
        })
        && populated("justifications", |j| {
            j["validator"].as_str().is_some_and(|s| !s.is_empty())
                && j["latestBlockHash"].as_str().is_some_and(valid_hash)
        })
}

fn cached_block(
    info: Value,
    head: &Value,
    finalized: &mut Option<FinalizedDeploys>,
    trust_empty: bool,
) -> Option<Value> {
    if info["blockHash"] == head["blockHash"] {
        // Even mutable finality and fault tolerance may differ across
        // snapshots. Prefer a fresh full read on any discrepancy.
        if info != *head {
            return None;
        }
        if let Some(deploys) = finalized.take() {
            if !complete_header(head) {
                return None;
            }
            let block = deploys.into_block(head).ok()?;
            validate_details(hash(head).ok()?, &block).ok()?;
            let mut ids = HashSet::new();
            for deploy in block["deploys"].as_array()? {
                let id = deploy["sig"].as_str()?;
                if id.is_empty()
                    || !ids.insert(id)
                    || deploy["deployer"].as_str()?.is_empty()
                    || deploy["phloPrice"].as_i64().is_some_and(|price| price < 0)
                {
                    return None;
                }
            }
            return Some(block);
        }
    }
    if trust_empty && info["deployCount"].as_i64() == Some(0) && complete_header(&info) {
        let mut block = serde_json::json!({"deploys":[]});
        block["blockInfo"] = info;
        return Some(block);
    }
    None
}

// Return whether this page accounts for the required finalized block. A
// bounded page may end earlier, and a partial page can still have a safe prefix.
fn check_identities(
    page: &HeightPage,
    head: &Value,
    pending: Option<&FinalizedAnchor>,
) -> Result<bool> {
    let (tip, live) = (height(head)?, hash(head)?);
    let check = |id: &str, h: i64| -> Result<()> {
        ensure!(id != live || h == tip, "finalized height mismatch for {id}");
        if let Some(saved) = pending {
            ensure!(
                id != saved.hash || h == saved.height,
                "finalized height mismatch for {id}"
            );
        }
        Ok(())
    };
    let mut seen = HashMap::new();
    for info in &page.blocks {
        let id = hash(info)?;
        check(id, height(info)?)?;
        if let Some(previous) = seen.insert(id, info) {
            ensure!(previous == info, "conflicting summaries for {id}");
        }
    }
    let mut missing = HashSet::new();
    for entry in page.pruned.iter().chain(&page.unavailable) {
        let id = entry.block_hash.as_str();
        check(id, entry.block_height)?;
        ensure!(
            !seen.contains_key(id) && missing.insert(id),
            "conflicting body classifications for {id}"
        );
    }
    let present = |id: &str| seen.contains_key(id) || missing.contains(id);
    // At the same height a later poll may name a different sibling. The
    // range must then account for both hashes. Higher tips have their own page.
    Ok(match pending {
        Some(saved) => present(&saved.hash) && (tip > saved.height || present(live)),
        None => present(live),
    })
}
struct Body {
    block: Value,
    trace: Option<Vec<u8>>,
}
enum TraceMode {
    AfterDetails,
    Cached,
    Repair,
}
#[derive(Clone)]
struct Reader {
    node: NodeClient,
    store: Store,
    metrics: Arc<Metrics>,
    transfers: bool,
    trace_limit: usize,
    delay: std::time::Duration,
}
impl Reader {
    async fn delay_before_node(&self) {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
    }
    async fn details(&self, id: &str) -> Result<Value> {
        self.delay_before_node().await;
        let start = Instant::now();
        let block = self.node.block_details(id).await?;
        self.metrics.stage("details", start.elapsed().as_secs_f64());
        validate_details(id, &block)?;
        Ok(block)
    }
    async fn with_trace(&self, block: Value, mode: TraceMode) -> Result<Body> {
        let info = &block["blockInfo"];
        let (h, id) = (height(info)?, hash(info)?);
        let force = matches!(mode, TraceMode::Repair);
        let trace = if (self.transfers || force)
            && h > 0
            && block["deploys"].as_array().is_some_and(|v| !v.is_empty())
            && (force || !self.store.has_block(id).await?)
        {
            // A reused body skipped the delay in details. Wait only if we
            // still need to contact the observer for synchronous replay.
            if matches!(mode, TraceMode::Cached) {
                self.delay_before_node().await;
            }
            let _fetch = self.metrics.time_stage("trace_fetch");
            Some(self.node.trace_bytes(id, self.trace_limit).await?)
        } else {
            None
        };
        Ok(Body { block, trace })
    }
    async fn read(&self, id: &str, cached: Option<Value>) -> Result<Body> {
        if let Some(block) = cached {
            validate_details(id, &block)?;
            self.with_trace(block, TraceMode::Cached).await
        } else {
            let block = self.details(id).await?;
            self.with_trace(block, TraceMode::AfterDetails).await
        }
    }
}
impl Sync {
    pub async fn new(
        mut store: Store,
        node: NodeClient,
        metrics: Arc<Metrics>,
        cfg: Config,
    ) -> Result<Self> {
        let coverage = Coverage::load(&store).await?;
        let saved = saved_boundary(&store, &coverage).await?;
        let pending = store
            .state(PENDING_FINALIZED)
            .await?
            .map(|s| serde_json::from_str(&s))
            .transpose()?;
        if let Some(height) = saved {
            if cfg.start != height {
                tracing::info!(
                    configured = cfg.start,
                    initial_history_height = height,
                    "resuming existing coverage from its durable cursor"
                );
            }
            store.start_height = height;
        }
        Ok(Self {
            store,
            node,
            metrics,
            cfg,
            coverage,
            boundary_saved: saved.is_some(),
            observed_tip: None,
            pending,
        })
    }
    /// Finalized block that the latest cycle fetched, so maintenance does not
    /// request the same header and bond list a second time.
    pub fn observed_tip(&self) -> Option<&Value> {
        self.observed_tip.as_ref()
    }
    fn reader(&self) -> Reader {
        Reader {
            node: self.node.clone(),
            store: self.store.clone(),
            metrics: self.metrics.clone(),
            transfers: self.cfg.transfers && self.store.replay_wake.is_none(),
            trace_limit: self.cfg.trace_limit,
            delay: self.cfg.delay,
        }
    }
    async fn commit(&mut self, body: Body, allowed: Option<&HashSet<String>>) -> Result<()> {
        let info = &body.block["blockInfo"];
        let id = hash(info)?;
        let h = height(info)?;
        let missing: Vec<_> = info["parentsHashList"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|p| self.coverage.known().contains(*p))
            .map(str::to_owned)
            .collect();
        let out = self
            .store
            .index_block(
                &body.block,
                body.trace,
                allowed.unwrap_or_else(|| self.coverage.known()),
            )
            .await?;
        if self.coverage.degraded(id, h, missing) {
            self.metrics.pruned(0, 1);
        }
        if out.inserted {
            self.metrics.committed(1, out.deploys, out.transfers);
            self.metrics.invalidate();
        }
        Ok(())
    }
    async fn checkpoint(&self, path: &[Frame]) -> Result<()> {
        if path.is_empty() {
            sqlx::query("DELETE FROM indexer_state WHERE key='ancestor_recovery_path'")
                .execute(&self.store.pool)
                .await?;
        } else {
            self.store
                .set_state("ancestor_recovery_path", &serde_json::to_string(path)?)
                .await?;
        }
        Ok(())
    }
    async fn recover(&mut self, mut path: Vec<Frame>, budget: &mut usize) -> Result<bool> {
        // Also remember verified pre-start parents while revisiting their child.
        let mut allowed = self.coverage.known().clone();
        while let Some((id, limit, _)) = path.last().cloned() {
            if *budget == 0 {
                self.checkpoint(&path).await?;
                return Ok(false);
            }
            *budget -= 1;
            if self.store.has_block(&id).await? || allowed.contains(&id) {
                path.pop();
                continue;
            }
            let reader = self.reader();
            let details = match reader.details(&id).await {
                Ok(b) => b,
                Err(e) => {
                    if e.is::<crate::node::ReplayHistoryGone>() {
                        return Err(e);
                    }
                    if matches!(
                        self.node.block_availability(&id).await?,
                        Availability::Pruned
                    ) {
                        // Persist the gap before saving the classification.
                        // Recovery can stop and restart before writing a child.
                        crate::replay::mark_gap(&self.store.pool, "transfer_gap_from", 0).await?;
                        self.coverage.classify(&id);
                        self.coverage.save(&self.store).await?;
                        allowed.insert(id);
                        path.pop();
                        continue;
                    }
                    return Err(e);
                }
            };
            let h = height(&details["blockInfo"])?;
            ensure!(
                h < limit && (path.len() != 1 || h == limit - 1),
                "invalid recovered ancestor height for {id}"
            );
            if h < self.store.start_height {
                allowed.insert(id);
                path.pop();
                continue;
            }
            let missing = self.store.missing_parents(&details, &allowed).await?;
            let mut unresolved = Vec::new();
            for parent in missing {
                // A below-start parent may have been verified in a prior checkpoint.
                if self.store.start_height > 0
                    && path.last().is_some_and(|p| p.2)
                    && let Ok(p) = self.node.block_details(&parent).await
                    && hash(&p["blockInfo"])? == parent
                    && height(&p["blockInfo"])? < self.store.start_height
                {
                    allowed.insert(parent);
                    continue;
                }
                unresolved.push(parent);
            }
            if unresolved.is_empty() {
                let body = reader.with_trace(details, TraceMode::AfterDetails).await?;
                self.commit(body, Some(&allowed)).await?;
                path.pop();
            } else {
                path.last_mut().unwrap().2 = true;
                path.extend(unresolved.into_iter().rev().map(|p| (p, h, false)));
            }
            self.coverage.save(&self.store).await?;
            self.checkpoint(&path).await?;
        }
        self.checkpoint(&path).await?;
        Ok(true)
    }
    async fn check_start(&self, start: i64, tip: i64) -> Result<()> {
        diagnose_start(start, tip, |h| async move {
            let page = self
                .node
                .blocks_by_height(h, h)
                .await
                .inspect_err(|_| self.metrics.set_unreachable())?;
            metadata_at(&page, h)
        })
        .await
    }
    pub async fn repair_history(&mut self) -> Result<()> {
        let reader = self.reader();
        let mut cursor = (-1i64, String::new());
        loop {
            let rows:Vec<(i64,String)>=sqlx::query_as("SELECT block_number,block_hash FROM blocks WHERE (block_number,block_hash)>($1,$2) ORDER BY block_number,block_hash LIMIT 128")
                .bind(cursor.0).bind(&cursor.1).fetch_all(&self.store.pool).await?;
            if rows.is_empty() {
                break;
            }
            for (h, id) in rows {
                let data = reader.details(&id).await?;
                ensure!(
                    height(&data["blockInfo"])? == h,
                    "repair height mismatch for {id}"
                );
                let mut allowed = self.coverage.known().clone();
                for parent in self.store.missing_parents(&data, &allowed).await? {
                    if self.store.start_height > 0
                        && let Ok(v) = reader.details(&parent).await
                        && height(&v["blockInfo"])? < self.store.start_height
                    {
                        allowed.insert(parent);
                        continue;
                    }
                    ensure!(
                        self.node.block_availability(&parent).await? == Availability::Pruned,
                        "repair requires missing ancestor {parent}"
                    );
                    crate::replay::mark_gap(&self.store.pool, "transfer_gap_from", 0).await?;
                    self.coverage.classify(&parent);
                    allowed.insert(parent);
                }
                let body = reader.with_trace(data, TraceMode::Repair).await?;
                self.store
                    .repair_block(&body.block, body.trace, &allowed)
                    .await?;
                self.coverage.save(&self.store).await?;
                cursor = (h, id);
            }
        }
        crate::replay::finish_repair(
            &self.store.pool,
            self.store.start_height > 0 || self.coverage.has_gaps(),
        )
        .await
    }
    async fn remember_tip(&mut self) -> Result<()> {
        let head = self.observed_tip().expect("current cycle header");
        let anchor = FinalizedAnchor {
            height: height(head)?,
            hash: hash(head)?.to_owned(),
        };
        self.store
            .set_state(PENDING_FINALIZED, &serde_json::to_string(&anchor)?)
            .await?;
        self.pending = Some(anchor);
        Ok(())
    }
    async fn clear_pending(&mut self) -> Result<()> {
        sqlx::query("DELETE FROM indexer_state WHERE key=$1")
            .bind(PENDING_FINALIZED)
            .execute(&self.store.pool)
            .await?;
        self.pending = None;
        Ok(())
    }
    pub async fn cycle(&mut self) -> Result<()> {
        let cursor = self.store.cursor().await?.unwrap_or(-1);
        self.observed_tip = None;
        // A crash can leave the anchor behind after the cursor commits.
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.height <= cursor || p.height < self.store.start_height)
        {
            self.clear_pending().await?;
        }
        let (last, deploys) = match self.node.finalized_for_sync().await {
            Ok(v) => v,
            Err(e) => {
                self.metrics.set_unreachable();
                return Err(e);
            }
        };
        let tip = height(&last)?;
        // Retry through one outstanding height before following a moving tip.
        let target = self.pending.as_ref().map_or(tip, |p| p.height);
        if let Some(saved) = &self.pending {
            ensure!(
                tip >= target && (tip == target || hash(&last)? != saved.hash),
                "finalized block conflicts with saved height {target}"
            );
        }
        let finalized = deploys.filter(|_| {
            target == tip
                && next_height(self.store.start_height, cursor, tip)
                    .is_some_and(|start| tip - start < self.cfg.batch)
        });
        self.observed_tip = Some(last);
        self.metrics.set_sync(tip, cursor);
        let mut budget = self.cfg.recovery_steps;
        if let Some(data) = self.store.state("ancestor_recovery_path").await?
            && !self
                .recover(serde_json::from_str(&data)?, &mut budget)
                .await?
        {
            return Ok(());
        }
        let Some(start) = next_height(self.store.start_height, cursor, target) else {
            return Ok(());
        };
        let end = target.min(start.saturating_add(self.cfg.batch - 1));
        let result = self
            .index_range(cursor, start, end, target, finalized, budget)
            .await;
        if end == target {
            if matches!(result, Ok(true)) {
                if self.pending.is_some() {
                    self.clear_pending().await?;
                }
            } else if self.pending.is_none() {
                // Includes failed range requests and interrupted body recovery.
                self.remember_tip().await?;
            }
        }
        result.map(|_| ())
    }
    async fn index_range(
        &mut self,
        mut cursor: i64,
        start: i64,
        end: i64,
        target: i64,
        mut finalized: Option<FinalizedDeploys>,
        mut budget: usize,
    ) -> Result<bool> {
        let page = self
            .node
            .blocks_by_height(start, end)
            .await
            .inspect_err(|_| self.metrics.set_unreachable())?;
        let head = self.observed_tip().expect("current cycle header");
        let present = check_identities(&page, head, self.pending.as_ref())?;
        if end == target && self.pending.is_none() && (!present || !page.unavailable.is_empty()) {
            // Save before committing any siblings or an earlier prefix.
            self.remember_tip().await?;
        }
        let mut rows: BTreeMap<i64, BTreeMap<String, Value>> = BTreeMap::new();
        for info in page.blocks {
            let h = height(&info)?;
            ensure!((start..=end).contains(&h), "out-of-range observer response");
            rows.entry(h)
                .or_default()
                .insert(hash(&info)?.to_owned(), info);
        }
        let pruned: HashSet<_> = page.pruned.iter().map(|v| v.block_height).collect();
        let unavailable: HashSet<_> = page.unavailable.iter().map(|v| v.block_height).collect();
        ensure!(
            pruned
                .iter()
                .chain(&unavailable)
                .all(|h| (start..=end).contains(h)),
            "out-of-range missing block"
        );
        if cursor < 0
            && !rows.contains_key(&start)
            && !pruned.contains(&start)
            && !unavailable.contains(&start)
        {
            let upper = rows
                .keys()
                .chain(&pruned)
                .chain(&unavailable)
                .copied()
                .min()
                .unwrap_or(target);
            self.check_start(start, upper).await?;
            return Ok(false);
        }
        if !self.boundary_saved {
            if !rows.contains_key(&start) && !pruned.contains(&start) {
                // Retryable metadata alone establishes no durable history on a
                // fresh database. Keep an operator's next startup choice open.
                bail!("observer reports retryable bodies at height {start}");
            }
            if start > 0 {
                crate::replay::mark_gap(&self.store.pool, "transfer_gap_from", 0).await?;
            }
            self.store
                .set_state(INITIAL_HEIGHT, &start.to_string())
                .await?;
            self.boundary_saved = true;
        }
        if let Some(first) = pruned.iter().min() {
            crate::replay::mark_gap(&self.store.pool, "transfer_gap_from", *first).await?;
        }
        self.metrics.pruned(self.coverage.page(&page.pruned), 0);
        self.coverage.save(&self.store).await?;
        // A restart can revisit committed siblings. Read their heights before
        // trusting the summary, and refetch bodies for rows that still need a size.
        let ids: Vec<&str> = rows
            .values()
            .flat_map(|group| group.keys().map(String::as_str))
            .collect();
        let mut stored = HashMap::new();
        if !ids.is_empty() {
            let records = sqlx::query_as::<_, (String, i64, bool)>(
                "SELECT block_hash, block_number, block_size IS NOT NULL
                 FROM blocks WHERE block_hash=ANY($1)",
            )
            .bind(&ids)
            .fetch_all(&self.store.pool)
            .await?;
            for (id, height, has_size) in records {
                stored.insert(id, (height, has_size));
            }
        }
        // Height markers follow all siblings, including the empty set at a pruned height.
        let mut jobs = Vec::new();
        let head = self.observed_tip.as_ref().expect("current cycle header");
        for h in start..=end {
            if !rows.contains_key(&h) && !pruned.contains(&h) && !unavailable.contains(&h) {
                break;
            }
            if let Some(group) = rows.remove(&h) {
                for (id, info) in group {
                    if let Some(&(stored_height, has_size)) = stored.get(&id) {
                        ensure!(
                            h == stored_height,
                            "summary height {h} disagrees with stored height {stored_height} for {id}"
                        );
                        if has_size {
                            continue;
                        }
                    }
                    let cached =
                        cached_block(info, head, &mut finalized, self.cfg.trust_empty_summaries);
                    jobs.push((h, Some((id, cached))));
                }
            }
            jobs.push((h, None));
            if unavailable.contains(&h) {
                break;
            }
        }
        drop(finalized);
        drop(rows);
        let width = self.cfg.prefetch + 1;
        let reader = self.reader();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let fetch = async move {
            let mut reads = stream::iter(jobs)
                .map(move |(h, id)| {
                    let reader = reader.clone();
                    async move {
                        let body = match id {
                            Some((id, cached)) => {
                                reader.read(&id, cached).await.map(|body| Some((id, body)))
                            }
                            None => Ok(None),
                        };
                        (h, body)
                    }
                })
                .buffered(width);
            while let Some(item) = reads.next().await {
                if sender.send(item).await.is_err() {
                    break;
                }
            }
            Ok::<(), anyhow::Error>(())
        };
        let write = async move {
            while let Some((h, body)) = receiver.recv().await {
                if let Some((id, body)) = body? {
                    ensure!(
                        height(&body.block["blockInfo"])? == h,
                        "summary/body height mismatch for {id}"
                    );
                    if let Err(error) = self.commit(body, None).await {
                        if !error.is::<crate::storage::MissingParents>() {
                            return Err(error);
                        }
                        let path = vec![(
                            id,
                            h.checked_add(1).ok_or_else(|| anyhow!("height overflow"))?,
                            false,
                        )];
                        self.checkpoint(&path).await?;
                        if !self.recover(path, &mut budget).await? {
                            return Ok(false);
                        }
                    }
                } else {
                    self.coverage.save(&self.store).await?;
                    if unavailable.contains(&h) {
                        bail!("observer reports retryable bodies at height {h}");
                    }
                    ensure!(
                        h != target || present,
                        "observer omitted the finalized block at height {h}"
                    );
                    self.store.advance_cursor(h).await?;
                    self.metrics.set_completed(h);
                    cursor = h;
                }
            }
            if cursor < end {
                bail!("observer returned an incomplete range after height {cursor}");
            }
            Ok(true)
        };
        let (_, complete) = tokio::try_join!(fetch, write)?;
        Ok(complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::MissingBlock;
    use serde_json::json;

    #[test]
    fn conflicting_block_identities_cannot_enter_the_prefetch_queue() {
        let info = json!({"blockNumber":1,"blockHash":"a"});
        let mut page = HeightPage {
            blocks: vec![info.clone()],
            ..Default::default()
        };
        assert!(check_identities(&page, &json!({"blockNumber":2,"blockHash":"a"}), None).is_err());
        page.blocks.push(json!({"blockNumber":2,"blockHash":"a"}));
        assert!(check_identities(&page, &json!({"blockNumber":2,"blockHash":"b"}), None).is_err());
        page.blocks.pop();
        page.unavailable.push(MissingBlock {
            block_hash: "a".into(),
            block_height: 1,
            prune_floor: 0,
        });
        assert!(check_identities(&page, &info, None).is_err());
    }

    #[test]
    fn finalized_identity_covers_served_pruned_and_unavailable_entries() -> Result<()> {
        let head = json!({"blockNumber":100,"blockHash":"a"});
        let later = json!({"blockNumber":101,"blockHash":"c"});
        let saved = FinalizedAnchor {
            height: 100,
            hash: "a".into(),
        };
        let sibling = json!({"blockNumber":100,"blockHash":"b"});
        let mut page = HeightPage {
            blocks: vec![sibling.clone()],
            ..Default::default()
        };
        assert!(!check_identities(&page, &head, None)?);
        assert!(!check_identities(&page, &later, Some(&saved))?);
        assert!(!check_identities(&page, &sibling, Some(&saved))?);
        page.blocks.push(head.clone());
        assert!(check_identities(&page, &sibling, Some(&saved))?);
        page.blocks.remove(0);
        assert!(!check_identities(&page, &sibling, Some(&saved))?);
        for h in [99, 100] {
            let entry = MissingBlock {
                block_hash: "a".into(),
                block_height: h,
                prune_floor: 0,
            };
            for page in [
                HeightPage {
                    blocks: vec![json!({"blockNumber":h,"blockHash":"a"})],
                    ..Default::default()
                },
                HeightPage {
                    pruned: vec![entry.clone()],
                    ..Default::default()
                },
                HeightPage {
                    unavailable: vec![entry],
                    ..Default::default()
                },
            ] {
                for result in [
                    check_identities(&page, &head, None),
                    check_identities(&page, &later, Some(&saved)),
                ] {
                    if h == 100 {
                        assert!(result?);
                    } else {
                        assert!(result.unwrap_err().to_string().contains("height mismatch"));
                    }
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_complete_matching_payloads_can_replace_a_detail_read() -> Result<()> {
        let id = "11".repeat(32);
        let parent = "22".repeat(32);
        let other = "33".repeat(32);
        let info = json!({
            "blockNumber":2,"blockHash":id,"preStateHash":parent,"postStateHash":id,
            "timestamp":1,"sig":"sig","sender":"sender","sigAlgorithm":"secp256k1",
            "version":1,"seqNum":1,"shardId":"shard","blockSize":"700",
            "isFinalized":false,"faultTolerance":-1.0,"deployCount":0,
            "parentsHashList":[parent,other],"bonds":[{"validator":"v","stake":1}],
            "justifications":[{"validator":"v","latestBlockHash":parent}]
        });
        assert!(cached_block(info.clone(), &Value::Null, &mut None, false).is_none());
        assert!(cached_block(info.clone(), &Value::Null, &mut None, true).is_some());
        for field in [
            "blockSize",
            "preStateHash",
            "parentsHashList",
            "justifications",
            "bonds",
            "deployCount",
        ] {
            let mut missing = info.clone();
            missing[field] = Value::Null;
            assert!(cached_block(missing, &Value::Null, &mut None, true).is_none());
        }
        let (port, server) = crate::node::sync_mock().await;
        let client = NodeClient::new(
            "127.0.0.1",
            port,
            port,
            "classic",
            std::time::Duration::from_secs(5),
            1024,
        )?;
        let mut head = info.clone();
        head["deployCount"] = json!(1);
        for (field, different) in [
            ("deployCount", json!(2)),
            ("parentsHashList", json!([other, parent])),
            ("faultTolerance", json!(0.5)),
            ("isFinalized", json!(true)),
        ] {
            let mut row = head.clone();
            row[field] = different;
            let (_, mut deploys) = client.finalized_for_sync().await?;
            assert!(cached_block(row, &head, &mut deploys, false).is_none());
        }
        let (_, mut deploys) = client.finalized_for_sync().await?;
        assert!(cached_block(info.clone(), &info, &mut deploys, true).is_none());
        let (_, mut deploys) = client.finalized_for_sync().await?;
        assert!(cached_block(head.clone(), &head, &mut deploys, false).is_some());
        assert!(deploys.is_none());
        server.abort();
        Ok(())
    }

    #[test]
    fn configured_start_applies_to_a_fresh_cursor_only() {
        assert_eq!(next_height(20, -1, 19), None);
        assert_eq!(next_height(20, -1, 20), Some(20));
        assert_eq!(next_height(200, 3, 5), Some(4));
        assert_eq!(next_height(0, 3, 5), Some(4));
        assert_eq!(next_height(0, i64::MAX, i64::MAX), None);
    }

    #[test]
    fn boundary_probe_respects_exact_requested_height_for_all_classifications() {
        let missing = MissingBlock {
            block_hash: "aa".into(),
            block_height: 9,
            prune_floor: 9,
        };
        for page in [
            HeightPage {
                blocks: vec![json!({"blockNumber":9,"blockHash":"a"})],
                ..Default::default()
            },
            HeightPage {
                pruned: vec![missing.clone()],
                ..Default::default()
            },
            HeightPage {
                unavailable: vec![missing],
                ..Default::default()
            },
        ] {
            assert!(metadata_at(&page, 9).unwrap());
            assert!(metadata_at(&page, 10).is_err());
        }
        assert!(!metadata_at(&HeightPage::default(), 9).unwrap());
    }

    #[tokio::test]
    async fn diagnostic_only_recommends_verified_later_metadata() {
        let e = diagnose_start(3, 100, async |h| Ok(matches!(h, 15 | 80 | 100)))
            .await
            .unwrap_err();
        assert!(e.is::<StartUnavailable>());
        assert!(e.to_string().contains("set START_FROM_BLOCK=100"));
        let e = diagnose_start(10, i64::MAX, async |h| Ok(h >= i64::MAX - 2))
            .await
            .unwrap_err();
        assert!(
            e.to_string()
                .contains(&format!("set START_FROM_BLOCK={}", i64::MAX - 2))
        );
    }

    #[tokio::test]
    async fn a_temporarily_empty_or_failed_probe_never_authorizes_a_new_start() {
        for tip in [3, 20] {
            let e = diagnose_start(3, tip, async |_| Ok(false))
                .await
                .unwrap_err();
            assert!(!e.is::<StartUnavailable>());
        }
        let e = diagnose_start(3, 20, async |h| {
            if h == 3 {
                Ok(false)
            } else {
                bail!("unreachable")
            }
        })
        .await
        .unwrap_err();
        assert!(!e.is::<StartUnavailable>());
        assert!(diagnose_start(3, 20, async |_| Ok(true)).await.is_ok());
    }
}
