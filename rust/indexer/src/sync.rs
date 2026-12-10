use crate::{
    config::Config,
    coverage::Coverage,
    metrics::Metrics,
    node::{Availability, NodeClient},
    storage::Store,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use futures::{StreamExt, stream};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
    time::Instant,
};

type Frame = (String, i64, bool);
pub struct Sync {
    pub store: Store,
    pub node: NodeClient,
    pub metrics: Arc<Metrics>,
    pub cfg: Config,
    coverage: Coverage,
}
#[derive(Debug)]
pub struct StartUnavailable(String);
impl std::fmt::Display for StartUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for StartUnavailable {}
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
struct Body {
    block: Value,
    trace: Option<Bytes>,
}
#[derive(Clone)]
struct Reader {
    node: NodeClient,
    store: Store,
    metrics: Arc<Metrics>,
    transfers: bool,
    delay: std::time::Duration,
}
impl Reader {
    async fn details(&self, id: &str) -> Result<Value> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let start = Instant::now();
        let block = self.node.block_details(id).await?;
        self.metrics.stage("details", start.elapsed().as_secs_f64());
        ensure!(
            hash(&block["blockInfo"])? == id,
            "observer returned the wrong hash for {id}"
        );
        height(&block["blockInfo"])?;
        let deploys = block["deploys"].as_array().context("missing deploy list")?;
        if let Some(count) = block["blockInfo"].get("deployCount") {
            ensure!(
                count.as_u64() == Some(deploys.len() as u64),
                "incomplete deployment list for {id}"
            );
        }
        Ok(block)
    }
    async fn with_trace(&self, block: Value, force: bool) -> Result<Body> {
        let info = &block["blockInfo"];
        let (h, id) = (height(info)?, hash(info)?);
        let trace = if (self.transfers || force)
            && h > 0
            && block["deploys"].as_array().is_some_and(|v| !v.is_empty())
            && (force || !self.store.has_block(id).await?)
        {
            let start = Instant::now();
            let bytes = self.node.trace_bytes(id).await?;
            self.metrics
                .stage("trace_fetch", start.elapsed().as_secs_f64());
            Some(bytes)
        } else {
            None
        };
        Ok(Body { block, trace })
    }
    async fn read(&self, id: &str) -> Result<Body> {
        self.with_trace(self.details(id).await?, false).await
    }
}
impl Sync {
    pub async fn new(
        store: Store,
        node: NodeClient,
        metrics: Arc<Metrics>,
        cfg: Config,
    ) -> Result<Self> {
        let coverage = Coverage::load(&store).await?;
        Ok(Self {
            store,
            node,
            metrics,
            cfg,
            coverage,
        })
    }
    fn reader(&self) -> Reader {
        Reader {
            node: self.node.clone(),
            store: self.store.clone(),
            metrics: self.metrics.clone(),
            transfers: self.cfg.transfers,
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
        let start = Instant::now();
        let out = self
            .store
            .index_block(
                &body.block,
                body.trace.as_deref(),
                allowed.unwrap_or_else(|| self.coverage.known()),
            )
            .await?;
        if self.coverage.degraded(id, h, missing) {
            self.metrics.pruned(0, 1);
        }
        self.metrics.stage("write", start.elapsed().as_secs_f64());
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
            if h < self.cfg.start {
                allowed.insert(id);
                path.pop();
                continue;
            }
            let missing = self.store.missing_parents(&details, &allowed).await?;
            let mut unresolved = Vec::new();
            for parent in missing {
                // A below-start parent may have been verified in a prior checkpoint.
                if self.cfg.start > 0
                    && path.last().is_some_and(|p| p.2)
                    && let Ok(p) = self.node.block_details(&parent).await
                    && hash(&p["blockInfo"])? == parent
                    && height(&p["blockInfo"])? < self.cfg.start
                {
                    allowed.insert(parent);
                    continue;
                }
                unresolved.push(parent);
            }
            if unresolved.is_empty() {
                let body = reader.with_trace(details, false).await?;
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
        let mut low = start.saturating_add(1).min(tip);
        let mut high = tip;
        while low < high {
            let mid = low + (high - low) / 2;
            let p = self.node.blocks_by_height(mid, mid).await?;
            if p.blocks.is_empty() && p.pruned.is_empty() && p.unavailable.is_empty() {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        let p = self.node.blocks_by_height(low, low).await?;
        if !p.blocks.is_empty() || !p.pruned.is_empty() || !p.unavailable.is_empty() {
            if low == start {
                return Ok(());
            }
            return Err(StartUnavailable(format!("observer has no history at START_FROM_BLOCK={start}; first visible height is {low}. Select an archive observer or explicitly accept that starting height")).into());
        }
        Err(StartUnavailable(format!(
            "observer cannot classify START_FROM_BLOCK={start} or probed height {low}"
        ))
        .into())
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
                    if self.cfg.start > 0
                        && let Ok(v) = reader.details(&parent).await
                        && height(&v["blockInfo"])? < self.cfg.start
                    {
                        allowed.insert(parent);
                        continue;
                    }
                    ensure!(
                        self.node.block_availability(&parent).await? == Availability::Pruned,
                        "repair requires missing ancestor {parent}"
                    );
                    self.coverage.classify(&parent);
                    allowed.insert(parent);
                }
                let body = reader.with_trace(data, true).await?;
                self.store
                    .repair_block(&body.block, body.trace.as_deref(), &allowed)
                    .await?;
                self.coverage.save(&self.store).await?;
                cursor = (h, id);
            }
        }
        sqlx::query("UPDATE indexer_state SET value='0',updated_at=now() WHERE key='native_transfer_backfill_required'").execute(&self.store.pool).await?;
        Ok(())
    }
    pub async fn cycle(&mut self) -> Result<()> {
        let mut cursor = self.store.cursor().await?.unwrap_or(-1);
        let last = match self.node.last_finalized_block().await {
            Ok(v) => v,
            Err(e) => {
                self.metrics.set_unreachable();
                return Err(e);
            }
        };
        let tip = height(&last)?;
        self.metrics.set_sync(tip, cursor);
        let mut budget = self.cfg.recovery_steps;
        if let Some(data) = self.store.state("ancestor_recovery_path").await?
            && !self
                .recover(serde_json::from_str(&data)?, &mut budget)
                .await?
        {
            return Ok(());
        }
        let start = self.cfg.start.max(cursor.saturating_add(1));
        if start > tip {
            return Ok(());
        }
        let end = tip.min(start.saturating_add(self.cfg.batch - 1));
        let page = self
            .node
            .blocks_by_height(start, end)
            .await
            .inspect_err(|_| self.metrics.set_unreachable())?;
        let mut rows: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
        for info in &page.blocks {
            let h = height(info)?;
            ensure!((start..=end).contains(&h), "out-of-range observer response");
            rows.entry(h).or_default().insert(hash(info)?.to_owned());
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
            return self.check_start(start, tip).await;
        }
        self.metrics.pruned(self.coverage.page(&page.pruned), 0);
        self.coverage.save(&self.store).await?;
        // Height markers follow all siblings, including the empty set at a pruned height.
        let mut jobs = Vec::new();
        for h in start..=end {
            if !rows.contains_key(&h) && !pruned.contains(&h) && !unavailable.contains(&h) {
                break;
            }
            if let Some(ids) = rows.get(&h) {
                for id in ids {
                    jobs.push((h, Some(id.clone())));
                }
            }
            jobs.push((h, None));
            if unavailable.contains(&h) {
                break;
            }
        }
        let width = self.cfg.prefetch + 1;
        let reader = self.reader();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let fetch = async move {
            let mut reads = stream::iter(jobs)
                .map(move |(h, id)| {
                    let reader = reader.clone();
                    async move {
                        let body = match id {
                            Some(id) => reader.read(&id).await.map(|body| Some((id, body))),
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
                            return Ok(());
                        }
                    }
                } else {
                    self.coverage.save(&self.store).await?;
                    if unavailable.contains(&h) {
                        bail!("observer reports retryable bodies at height {h}");
                    }
                    self.store.advance_cursor(h).await?;
                    self.metrics.set_completed(h);
                    cursor = h;
                }
            }
            if cursor < end {
                bail!("observer returned an incomplete range after height {cursor}");
            }
            Ok(())
        };
        tokio::try_join!(fetch, write)?;
        Ok(())
    }
}
