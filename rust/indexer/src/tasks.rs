use crate::{
    config::{Config, setting},
    metrics::Metrics,
    node::NodeClient,
    storage::Store,
};
use anyhow::{Context, Result};
use futures::future::join_all;
use num_bigint::BigUint;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::sleep;

#[derive(Clone)]
pub struct Tasks {
    pub cfg: Config,
    pub node: NodeClient,
    pub db: Store,
    pub metrics: Arc<Metrics>,
    pub alerts: crate::alerts::Alerts,
}
#[derive(Default, serde::Serialize)]
pub struct Verdicts {
    checked: u64,
    confirmed: u64,
    negative: u64,
    unknown: u64,
    unavailable: u64,
    promoted: u64,
}
/// Stake-weighted consensus participation for the finalized bond list that the
/// sync loop and the validator refresh already fetched.
fn consensus(bonds: &[Value], validators: &[Value], height: i64, threshold: f64) -> Result<Value> {
    let active: HashSet<_> = validators
        .iter()
        .filter_map(|v| v["validator"].as_str())
        .collect();
    let mut total = BigUint::default();
    let mut active_stake = BigUint::default();
    for bond in bonds {
        let stake: BigUint = bond["stake"]
            .as_number()
            .context("invalid bond")?
            .to_string()
            .parse()?;
        total += &stake;
        if active.contains(
            bond["validator"]
                .as_str()
                .context("missing validator key")?,
        ) {
            active_stake += stake;
        }
    }
    let ratio = if total == BigUint::default() {
        0.0
    } else {
        active_stake.to_string().parse::<f64>()? / total.to_string().parse::<f64>()?
    };
    let status = if ratio > threshold {
        "healthy"
    } else if ratio > 1.0 - threshold {
        "degraded"
    } else {
        "critical"
    };
    Ok(
        json!({"current_block":height,"total_bonded_validators":bonds.len(),"active_validators":validators.len(),
        "validators_in_quarantine":bonds.len().saturating_sub(validators.len()),"participation_rate":ratio*100.0,"status":status}),
    )
}

impl Tasks {
    async fn verdicts(
        &self,
        rows: &[(i64, String)],
        dry_run: bool,
        counts: &mut Verdicts,
    ) -> Result<()> {
        let mut positive = Vec::new();
        for (_, id) in rows {
            counts.checked += 1;
            match self.node.is_block_finalized(id).await {
                Ok(Some(true)) => {
                    counts.confirmed += 1;
                    positive.push(id.clone());
                }
                Ok(Some(false)) => {
                    counts.negative += 1;
                    self.metrics.finality("not_finalized", false);
                }
                Ok(None) => {
                    counts.unknown += 1;
                    self.metrics.finality("unknown", false);
                }
                Err(_) => {
                    counts.unavailable += 1;
                    self.metrics.finality("unavailable", false);
                }
            }
        }
        let changed = if dry_run || positive.is_empty() {
            0
        } else {
            self.db.set_finalized(&positive).await?
        };
        counts.promoted += changed;
        if changed > 0 {
            self.metrics.invalidate();
        }
        for i in 0..positive.len() {
            self.metrics.finality("finalized", (i as u64) < changed);
        }
        Ok(())
    }
    pub async fn backfill(
        &self,
        from: i64,
        to: Option<i64>,
        batch: i64,
        dry_run: bool,
    ) -> Result<()> {
        let max: Option<i64> = sqlx::query_scalar("SELECT max(block_number) FROM blocks")
            .fetch_one(&self.db.pool)
            .await?;
        let last = max.unwrap_or(-1).min(to.unwrap_or(i64::MAX));
        let mut cursor = (from - 1, String::new());
        let mut totals = Verdicts::default();
        loop {
            let rows:Vec<(i64,String)>=sqlx::query_as("SELECT block_number,block_hash FROM blocks WHERE finalization_status='unfinalized' AND block_number BETWEEN $1 AND $2 AND (block_number,block_hash)>($3,$4) ORDER BY block_number,block_hash LIMIT $5")
                .bind(from).bind(last).bind(cursor.0).bind(&cursor.1).bind(batch).fetch_all(&self.db.pool).await?;
            self.verdicts(&rows, dry_run, &mut totals).await?;
            if rows.len() < batch as usize {
                break;
            }
            cursor = rows.last().unwrap().clone();
        }
        println!("{}", serde_json::to_string(&totals)?);
        anyhow::ensure!(
            totals.unavailable == 0,
            "some finality verdicts were unavailable"
        );
        Ok(())
    }
    pub async fn finality(&self, recent: bool) -> Result<()> {
        let key = if recent {
            "block_finality_status"
        } else {
            "block_finality_history_status"
        };
        let delay = self.cfg.interval.max(Duration::from_secs(1));
        loop {
            if let Err(e) = self.finality_pass(recent, key, delay).await {
                tracing::warn!(%e,key,"finality sweep failed");
            }
            sleep(delay).await;
        }
    }
    async fn finality_pass(&self, recent: bool, key: &str, delay: Duration) -> Result<()> {
        let lfb = self.metrics.observation().tip;
        let tip = self
            .db
            .cursor()
            .await?
            .unwrap_or(-1)
            .min(lfb.unwrap_or(i64::MAX));
        let split = (tip - self.cfg.finality_window + 1).max(0);
        let mut last = if recent { tip } else { split - 1 };
        if !recent && let Some(s) = self.db.state(key).await? {
            let v: Value = serde_json::from_str(&s)?;
            if let Some(saved) = v["next_height"].as_i64() {
                last = last.min(saved);
            }
        }
        let first = if recent { split } else { (last - 511).max(0) };
        let mut totals = Verdicts::default();
        let mut page_before = (last.saturating_add(1), String::new());
        while page_before.0 >= first && first <= last {
            let rows:Vec<(i64,String)>=sqlx::query_as("SELECT block_number,block_hash FROM blocks WHERE finalization_status='unfinalized' AND block_number BETWEEN $1 AND $2 AND (block_number,block_hash)<($3,$4) ORDER BY block_number DESC,block_hash DESC LIMIT 16")
                .bind(first).bind(last).bind(page_before.0).bind(&page_before.1).fetch_all(&self.db.pool).await?;
            self.verdicts(&rows, false, &mut totals).await?;
            if rows.len() < 16 {
                break;
            }
            page_before = rows.last().unwrap().clone();
            sleep(delay).await;
        }
        let remaining:i64=sqlx::query_scalar("SELECT count(*) FROM blocks WHERE finalization_status='unfinalized' AND block_number BETWEEN $1 AND $2")
            .bind(first).bind(last).fetch_one(&self.db.pool).await?;
        let mut status = serde_json::to_value(totals)?;
        status.as_object_mut().unwrap().extend(json!({"scope":if recent{"recent"}else{"history"},"remaining":remaining,"from_height":(first<=last).then_some(first),"to_height":(first<=last).then_some(last),"finalized_height":lfb,"updated_at":chrono::Utc::now().to_rfc3339()}).as_object().unwrap().clone());
        if !recent && first <= last {
            status["next_height"] = json!((first > 0).then_some(first - 1));
        }
        self.db.set_state(key, &status.to_string()).await
    }
    pub async fn observe(&self) -> Result<()> {
        let margin = setting("RETENTION_ALERT_BLOCKS", 50i64)?;
        loop {
            let floor = self.node.retention_floor().await.unwrap_or(None);
            self.metrics.set_floor(floor);
            if let (Some(f), Some(cursor)) = (floor, self.db.cursor().await?)
                && f > 0
                && cursor - f < margin
            {
                self.alerts.notify_with_context(
                    "retention_margin_low",
                    "Index cursor is close to the observer retention floor",
                    vec![
                        ("margin_blocks", (cursor - f).to_string()),
                        ("prune_floor", f.to_string()),
                        ("last_indexed", cursor.to_string()),
                    ],
                );
            }
            if let Ok(Some(id)) = self.node.observer_id().await {
                sqlx::query("INSERT INTO indexer_state AS s (key,value,updated_at) VALUES ('observer_identity',jsonb_build_object('current',$1::text,'previous',null)::text,now()) ON CONFLICT(key) DO UPDATE SET value=jsonb_build_object('current',$1::text,'previous',s.value::jsonb->>'current','changed_at',now())::text,updated_at=now() WHERE s.value::jsonb->>'current' IS DISTINCT FROM $1::text").bind(id).execute(&self.db.pool).await?;
            }
            sleep(Duration::from_secs(30)).await;
        }
    }
    pub async fn maintenance(
        &self,
        epoch: &mut i64,
        stats: &mut i64,
        verified: &mut Option<i64>,
        tip: Option<&Value>,
    ) -> Result<()> {
        let h = self.db.cursor().await?.unwrap_or(-1);
        // The sync loop already read the finalized header for this cycle, so reuse
        // its bond list. Ask the observer again only when the cycle stopped early.
        let tip_height = tip
            .and_then(|block| block["blockNumber"].as_i64())
            .unwrap_or(h);
        let bonds = match tip.and_then(|block| block["bonds"].as_array()) {
            Some(bonds) => bonds.clone(),
            None => self.node.bonds().await?["bonds"]
                .as_array()
                .context("invalid bond list")?
                .clone(),
        };
        let epoch_due = h - *epoch >= 100;
        let stats_due = h - *stats >= 50;
        let membership = if !bonds.is_empty() || epoch_due || stats_due {
            self.node.active_validators().await
        } else {
            Ok(Vec::new())
        };
        if !bonds.is_empty() {
            // Finalized stakes remain authoritative during a membership outage.
            self.db
                .refresh_validators(&bonds, membership.as_deref().ok(), h)
                .await?;
        }
        if let Ok(active) = &membership {
            if stats_due {
                let data = consensus(
                    &bonds,
                    active,
                    tip_height,
                    setting("FAULT_TOLERANCE_THRESHOLD", 0.67)?,
                )?;
                self.db.record_network_stats(&data, h).await?;
                *stats = h;
            }
            if epoch_due {
                let data = self.node.epoch_info().await?;
                self.db
                    .record_epoch(&data, h, active.len().try_into()?)
                    .await?;
                *epoch = h;
            }
        }
        if h >= 0 && verified.is_none_or(|v| h - v >= 500) {
            let chain = self.node.main_chain(20).await?;
            let mismatches = self.db.verify_main_chain(&chain, h).await?;
            if !mismatches.is_empty() {
                self.metrics.invalidate();
                self.alerts.notify_with_context(
                    "chain_reorg_detected",
                    "Canonical hashes differ from indexed blocks",
                    vec![(
                        "heights",
                        mismatches
                            .iter()
                            .take(6)
                            .map(|(h, _)| h.to_string())
                            .collect::<Vec<_>>()
                            .join(", "),
                    )],
                );
                tracing::warn!(?mismatches, "canonical hash mismatch");
            }
            *verified = Some(h);
        }
        // Chain verification can run during an outage. Retry the membership lookup
        // on the next cycle, even if the cursor stays at the same height.
        membership.map(|_| ())
    }
    pub async fn pending(&self) -> Result<()> {
        let clients = self
            .cfg
            .pending_nodes
            .iter()
            .map(|(host, port)| {
                NodeClient::new(
                    host,
                    *port,
                    self.cfg.http,
                    &self.cfg.protocol,
                    self.cfg.pending_timeout,
                    self.cfg.grpc_limit,
                )
                .map(|c| c.with_metrics(self.metrics.clone()))
            })
            .collect::<Result<Vec<_>>>()?;
        if clients.is_empty() {
            self.db.clear_pending().await?;
            return std::future::pending().await;
        }
        let mut snapshots = vec![None; clients.len()];
        let mut written = None;
        let mut status = String::new();
        let mut heartbeat = Instant::now();
        let mut failures = 0usize;
        let threshold = setting("SYNC_STALL_THRESHOLD", 3usize)?.max(1);
        loop {
            let start = Instant::now();
            let results = join_all(clients.iter().map(|c| c.pending_deploys(None))).await;
            let now = Instant::now();
            let mut reachable = 0;
            let mut extra = 0;
            let mut merged: BTreeMap<String, Value> = BTreeMap::new();
            for (slot, result) in snapshots.iter_mut().zip(results) {
                match result {
                    Ok(v) => {
                        *slot = Some((now, v));
                        reachable += 1;
                    }
                    Err(_)
                        if slot.as_ref().is_some_and(|(t, _)| {
                            now.duration_since(*t) >= Duration::from_secs(30)
                        }) =>
                    {
                        *slot = None
                    }
                    _ => {}
                }
                if let Some((_, data)) = slot.as_ref() {
                    let rows = data["deploys"]
                        .as_array()
                        .context("invalid pending snapshot")?;
                    extra += data["totalAvailable"]
                        .as_u64()
                        .unwrap_or(rows.len() as u64)
                        .saturating_sub(rows.len() as u64);
                    for row in rows {
                        if let Some(sig) = row["sig"].as_str().filter(|s| !s.is_empty()) {
                            let previous =
                                merged.entry(sig.to_owned()).or_insert_with(|| row.clone());
                            if previous["isRejected"] == true && row["isRejected"] != true {
                                *previous = row.clone();
                            }
                        }
                    }
                }
            }
            let count = merged.len();
            let current=json!({"nodes":clients.len(),"reachable":reachable,"count":count,"total_available":count as u64+extra,"interval_ms":self.cfg.pending_interval.as_millis()}).to_string();
            let rows: Vec<_> = merged.into_values().collect();
            let need_write = written.as_ref() != Some(&rows) || current != status;
            let heartbeat_due =
                heartbeat.elapsed() + self.cfg.pending_interval >= Duration::from_secs(10);
            let saved = if need_write {
                self.db.replace_pending(&rows, &current).await
            } else if heartbeat_due {
                self.db.set_state("pending_deploys_status", &current).await
            } else {
                Ok(())
            };
            let failed = reachable == 0 || saved.is_err();
            match saved {
                Ok(()) if need_write || heartbeat_due => {
                    heartbeat = Instant::now();
                    written = Some(rows);
                    status = current;
                }
                Ok(()) => {}
                Err(e) => tracing::warn!(%e,"pending snapshot write failed"),
            }
            self.metrics.pending_snapshot(
                clients.len(),
                reachable,
                count,
                start.elapsed().as_secs_f64(),
            );
            if failed {
                failures += 1;
                self.metrics.pending_poll("failed");
                if failures == threshold {
                    self.alerts.notify(
                        "pending_deploys_stalled",
                        "Consecutive pending deploy refreshes failed",
                    );
                }
            } else {
                failures = 0;
            }
            sleep(self.cfg.pending_interval.saturating_sub(start.elapsed())).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(spec: &[(&str, &str)]) -> Vec<Value> {
        spec.iter()
            .map(|(validator, stake)| {
                serde_json::from_str(&format!(r#"{{"validator":"{validator}","stake":{stake}}}"#))
                    .expect("valid bond")
            })
            .collect()
    }

    #[test]
    fn consensus_weights_bonded_stake() {
        let bonds = listed(&[("a", "60"), ("b", "30"), ("c", "10")]);
        let active = vec![json!({"validator":"a"}), json!({"validator":"b"})];
        let value = consensus(&bonds, &active, 42, 0.67).unwrap();
        assert_eq!(value["participation_rate"], 90.0);
        assert_eq!(value["status"], "healthy");
        assert_eq!(value["validators_in_quarantine"], 1);
        assert_eq!(value["current_block"], 42);

        let value = consensus(&bonds, &active[..1], 42, 0.67).unwrap();
        assert_eq!(value["status"], "degraded");

        let value = consensus(&bonds, &active[1..], 42, 0.67).unwrap();
        assert_eq!(value["status"], "critical");
    }

    #[test]
    fn consensus_keeps_large_stakes_exact() {
        let bonds = listed(&[
            ("a", "1000000000000000000000000"),
            ("b", "10000000000000000000000"),
        ]);
        let active = vec![json!({"validator":"a"})];
        let value = consensus(&bonds, &active, 7, 0.67).unwrap();
        assert_eq!(value["active_validators"], 1);
        assert_eq!(value["total_bonded_validators"], 2);
        assert_eq!(value["status"], "healthy");
        let rate = value["participation_rate"].as_f64().unwrap();
        assert!((rate - 99.0099).abs() < 0.001, "{rate}");
        assert_eq!(value["current_block"], 7);
    }
}
