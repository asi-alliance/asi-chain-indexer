use chrono::{DateTime, Utc};
use prometheus::{
    Gauge, Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, Opts, Registry,
    TextEncoder, core::Collector,
};
use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

const WINDOW: u64 = 60;
const NODE_BUCKETS: &[f64] = &[0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0];
const HTTP_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
const STAGE_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

#[derive(Default, Clone)]
pub struct SyncObservation {
    pub tip: Option<i64>,
    pub observed: Option<DateTime<Utc>>,
    pub reachable: bool,
}

/// Last completed sample of each stage. Prefetch can run ahead of the writer.
#[derive(Clone, Copy, Default, serde::Serialize)]
pub(crate) struct ReplayStats {
    pub trace_bytes: Option<u64>,
    pub oversized: Option<bool>,
    pub trace_fetch_seconds: Option<f64>,
    pub trace_decode_seconds: Option<f64>,
    pub decode_failed: Option<bool>,
    pub pool_wait_seconds: Option<f64>,
    pub transaction_seconds: Option<f64>,
}

pub(crate) struct StageTimer<'a> {
    metrics: &'a Metrics,
    stage: &'static str,
    start: Instant,
}

impl Drop for StageTimer<'_> {
    fn drop(&mut self) {
        self.metrics
            .stage(self.stage, self.start.elapsed().as_secs_f64());
    }
}

/// One-second buckets bounded by the fixed 60-second wall-clock window.
#[derive(Default)]
struct Commits(VecDeque<(u64, u64)>);
impl Commits {
    fn expire(&mut self, now: u64) {
        while self
            .0
            .front()
            .is_some_and(|(t, _)| now.saturating_sub(*t) >= WINDOW)
        {
            self.0.pop_front();
        }
    }
    fn add(&mut self, now: u64, count: u64) {
        self.expire(now);
        if let Some((t, n)) = self.0.back_mut()
            && *t == now
        {
            *n += count;
        } else {
            self.0.push_back((now, count));
        }
    }
    fn rate(&mut self, now: u64) -> f64 {
        self.expire(now);
        self.0.iter().map(|(_, n)| n).sum::<u64>() as f64 / WINDOW as f64
    }
}

pub struct Metrics {
    registry: Registry,
    #[cfg(target_os = "linux")]
    process: prometheus::process_collector::ProcessCollector,
    blocks: IntCounter,
    deployments: IntCounter,
    transfers: IntCounter,
    tip: Gauge,
    reachable: Gauge,
    observed: Gauge,
    lag: Gauge,
    height: Gauge,
    floor: Gauge,
    margin: Gauge,
    pruned_hashes: IntCounter,
    degraded: IntCounter,
    gone: IntCounter,
    pub(crate) replay_bytes: IntCounter,
    replay_jobs: prometheus::GaugeVec,
    replay_partial: Gauge,
    replay_lag: Gauge,
    replay_oldest: Gauge,
    finality_verdicts: IntCounterVec,
    promotions: IntCounter,
    sync_duration: Histogram,
    node_duration: HistogramVec,
    stage_duration: HistogramVec,
    trace_bytes: Histogram,
    trace_oversized: IntCounter,
    decode_failures: IntCounter,
    replay: Mutex<ReplayStats>,
    http_duration: HistogramVec,
    loop_lag: Histogram,
    pending_count: Gauge,
    pending_configured: Gauge,
    pending_reachable: Gauge,
    pending_errors: IntCounter,
    pending_duration: Gauge,
    chain_tps: Gauge,
    chain_window_end: Gauge,
    index_tps: Gauge,
    pub(crate) cache_hits: IntCounterVec,
    pub(crate) cache_misses: IntCounterVec,
    pub(crate) cache_evictions: IntCounterVec,
    pub(crate) cache_enabled: Gauge,
    pub(crate) cache_entries: Gauge,
    pub(crate) generation: AtomicU64,
    start: Instant,
    commits: Mutex<Commits>,
    sync: Mutex<SyncObservation>,
    pub(crate) running: AtomicBool,
}

fn register<T: Collector + Clone + 'static>(registry: &Registry, metric: T) -> T {
    registry
        .register(Box::new(metric.clone()))
        .expect("unique static metric descriptor");
    metric
}

impl Default for Metrics {
    fn default() -> Self {
        let r = Registry::new_custom(Some("indexer".into()), None).expect("valid namespace");
        let gauge = |name, help| register(&r, Gauge::new(name, help).expect("valid gauge"));
        let counter =
            |name, help| register(&r, IntCounter::new(name, help).expect("valid counter"));
        let counts = |name, help, labels: &[&str]| {
            register(
                &r,
                IntCounterVec::new(Opts::new(name, help), labels).expect("valid counter labels"),
            )
        };
        let histogram = |name, help, buckets: &[f64]| {
            register(
                &r,
                Histogram::with_opts(HistogramOpts::new(name, help).buckets(buckets.to_vec()))
                    .expect("valid histogram"),
            )
        };
        let histograms = |name, help, buckets: &[f64], labels: &[&str]| {
            register(
                &r,
                HistogramVec::new(
                    HistogramOpts::new(name, help).buckets(buckets.to_vec()),
                    labels,
                )
                .expect("valid histogram labels"),
            )
        };
        let m = Self {
            blocks: counter(
                "blocks_indexed_total",
                "Committed blocks indexed by this process.",
            ),
            deployments: counter(
                "deployments_indexed_total",
                "Committed deployments indexed by this process.",
            ),
            transfers: counter(
                "transfers_extracted_total",
                "Committed native transfer ledger entries.",
            ),
            tip: gauge(
                "chain_tip_height",
                "Last finalized height observed by the sync loop.",
            ),
            reachable: gauge(
                "node_reachable",
                "Whether the latest sync-loop tip request succeeded.",
            ),
            observed: gauge(
                "chain_tip_observed_timestamp_seconds",
                "Unix timestamp of the last successful tip observation.",
            ),
            lag: gauge(
                "sync_lag_blocks",
                "Distance from the committed cursor to the observed finalized height.",
            ),
            height: gauge("last_block_height", "Last covered cursor height."),
            floor: gauge(
                "prune_floor_height",
                "Highest reported permanent prune floor.",
            ),
            margin: gauge(
                "retention_margin_blocks",
                "Committed cursor height minus the prune floor.",
            ),
            pruned_hashes: counter(
                "pruned_block_hashes_total",
                "Permanently pruned block hashes newly observed.",
            ),
            degraded: counter(
                "pruned_degraded_blocks_total",
                "Indexed blocks with a pruned ancestor.",
            ),
            replay_bytes: counter(
                "transfer_replay_bytes_total",
                "Bytes in complete reports downloaded by transfer workers.",
            ),
            replay_jobs: register(
                &r,
                prometheus::GaugeVec::new(
                    Opts::new(
                        "transfer_replay_jobs",
                        "Transfer jobs by state. Blocked and retrying are subsets of pending.",
                    ),
                    &["state"],
                )
                .expect("valid replay gauges"),
            ),
            replay_partial: gauge(
                "transfer_replay_partial",
                "History contains pruned, skipped or unverified transfers.",
            ),
            replay_lag: gauge(
                "transfer_replay_lag_blocks",
                "Cursor heights since the first incomplete transfer block.",
            ),
            replay_oldest: gauge(
                "transfer_replay_oldest_seconds",
                "Age of the oldest unfinished transfer replay.",
            ),
            gone: counter(
                "replay_history_gone_total",
                "Replay requests returning HTTP 410.",
            ),
            finality_verdicts: counts(
                "block_finality_verdicts_total",
                "Observer block finality verdicts.",
                &["verdict"],
            ),
            promotions: counter(
                "block_finality_promotions_total",
                "Stored blocks promoted to finalized.",
            ),
            sync_duration: histogram(
                "sync_duration_seconds",
                "Duration of a sync cycle.",
                &[0.1, 0.5, 1., 2., 5., 10., 30., 60., 120., 300., 600.],
            ),
            node_duration: histograms(
                "node_request_duration_seconds",
                "Duration of sync-loop node requests.",
                NODE_BUCKETS,
                &["request"],
            ),
            stage_duration: histograms(
                "block_stage_duration_seconds",
                "Duration of block processing stages.",
                STAGE_BUCKETS,
                &["stage"],
            ),
            trace_bytes: histogram(
                "trace_bytes",
                "Replay body bytes received or reported at rejection.",
                &[
                    1024., 16384., 262144., 1048576., 4194304., 16777216., 67108864., 268435456.,
                ],
            ),
            trace_oversized: counter(
                "trace_oversized_total",
                "Replay bodies exceeding the configured limit.",
            ),
            decode_failures: counter("trace_decode_failures_total", "Invalid replay reports."),
            replay: Mutex::default(),
            http_duration: histograms(
                "http_request_duration_seconds",
                "Monitoring and API request latency by route template.",
                HTTP_BUCKETS,
                &["endpoint", "method", "status"],
            ),
            loop_lag: histogram(
                "event_loop_lag_seconds",
                "Tokio task wake delay beyond its scheduled 100ms sleep.",
                &[0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1., 2.5, 5.],
            ),
            pending_count: gauge(
                "pending_deploys",
                "Deployments in the most recent merged snapshot.",
            ),
            pending_configured: gauge(
                "pending_deploy_nodes_configured",
                "Configured pending-deployment validator nodes.",
            ),
            pending_reachable: gauge(
                "pending_deploy_nodes_reachable",
                "Reachable pending-deployment validator nodes.",
            ),
            pending_errors: counter(
                "pending_deploy_refresh_failures_total",
                "Pending deployment refresh failures.",
            ),
            pending_duration: gauge(
                "pending_deploy_refresh_duration_seconds",
                "Last pending refresh duration.",
            ),
            chain_tps: gauge(
                "chain_deployments_per_second",
                "Stored deploy inclusions in the 60s ending at the latest indexed non-genesis block timestamp, divided by 60.",
            ),
            chain_window_end: gauge(
                "chain_tps_window_end_timestamp_seconds",
                "Block-time end of the chain TPS window.",
            ),
            index_tps: gauge(
                "indexing_deployments_per_second",
                "Newly committed deployments in this process over the last 60 wall-clock seconds, divided by 60.",
            ),
            cache_hits: counts("read_cache_hits_total", "Read cache hits.", &["endpoint"]),
            cache_misses: counts(
                "read_cache_misses_total",
                "Read cache misses.",
                &["endpoint"],
            ),
            cache_evictions: counts(
                "read_cache_evictions_total",
                "Read cache evictions.",
                &["reason"],
            ),
            cache_enabled: gauge("read_cache_enabled", "Whether read caching is enabled."),
            cache_entries: gauge(
                "read_cache_entries",
                "Entries in the current read-cache generation.",
            ),
            registry: r,
            #[cfg(target_os = "linux")]
            process: prometheus::process_collector::ProcessCollector::for_self(),
            generation: AtomicU64::default(),
            start: Instant::now(),
            commits: Mutex::default(),
            sync: Mutex::default(),
            running: AtomicBool::default(),
        };
        for g in [
            &m.tip,
            &m.observed,
            &m.lag,
            &m.floor,
            &m.margin,
            &m.chain_tps,
            &m.chain_window_end,
        ] {
            g.set(f64::NAN);
        }
        m.height.set(-1.0);
        m
    }
}

impl Metrics {
    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::Relaxed);
    }
    pub fn set_sync(&self, tip: i64, completed: i64) {
        let now = Utc::now();
        *self.sync.lock().expect("sync lock") = SyncObservation {
            tip: Some(tip),
            observed: Some(now),
            reachable: true,
        };
        self.tip.set(tip as f64);
        self.reachable.set(1.);
        self.observed.set(now.timestamp_millis() as f64 / 1000.);
        self.set_completed(completed);
    }
    pub fn set_unreachable(&self) {
        self.sync.lock().expect("sync lock").reachable = false;
        self.reachable.set(0.);
        self.lag.set(f64::NAN);
    }
    pub fn set_completed(&self, h: i64) {
        let obs = self.sync.lock().expect("sync lock");
        self.height.set(h as f64);
        self.lag.set(
            obs.tip
                .filter(|_| obs.reachable)
                .map_or(f64::NAN, |tip| tip.saturating_sub(h).max(0) as f64),
        );
        self.margin.set(h as f64 - self.floor.get());
    }
    pub fn observation(&self) -> SyncObservation {
        self.sync.lock().expect("sync lock").clone()
    }
    pub(crate) fn cursor_unavailable(&self) {
        self.lag.set(f64::NAN);
        self.margin.set(f64::NAN);
    }
    pub fn set_floor(&self, floor: Option<i64>) {
        self.floor.set(floor.map_or(f64::NAN, |f| f as f64));
        self.margin.set(self.height.get() - self.floor.get());
    }
    pub fn committed(&self, blocks: u64, deployments: u64, transfers: u64) {
        self.blocks.inc_by(blocks);
        self.deployments.inc_by(deployments);
        self.transfers.inc_by(transfers);
        self.commits
            .lock()
            .expect("throughput lock")
            .add(self.start.elapsed().as_secs(), deployments);
        self.invalidate();
    }
    pub fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        self.cache_entries.set(0.);
    }
    pub fn stage(&self, name: &'static str, seconds: f64) {
        self.stage_duration
            .with_label_values(&[name])
            .observe(seconds);
        match name {
            "trace_fetch" => self.replay.lock().unwrap().trace_fetch_seconds = Some(seconds),
            "pool_wait" => self.replay.lock().unwrap().pool_wait_seconds = Some(seconds),
            "transaction" => self.replay.lock().unwrap().transaction_seconds = Some(seconds),
            _ => {}
        }
    }
    pub fn time_stage(&self, stage: &'static str) -> StageTimer<'_> {
        StageTimer {
            metrics: self,
            stage,
            start: Instant::now(),
        }
    }
    pub fn trace_size(&self, bytes: u64, oversized: bool) {
        self.trace_bytes.observe(bytes as f64);
        if oversized {
            self.trace_oversized.inc();
        }
        let mut replay = self.replay.lock().unwrap();
        replay.trace_bytes = Some(bytes);
        replay.oversized = Some(oversized);
    }
    pub fn trace_decode(&self, seconds: f64, failed: bool) {
        self.stage("trace_decode", seconds);
        if failed {
            self.decode_failures.inc();
        }
        let mut replay = self.replay.lock().unwrap();
        replay.trace_decode_seconds = Some(seconds);
        replay.decode_failed = Some(failed);
    }
    pub fn replay(&self) -> ReplayStats {
        *self.replay.lock().unwrap()
    }
    pub fn node_request(&self, name: &'static str, seconds: f64) {
        self.node_duration
            .with_label_values(&[name])
            .observe(seconds);
    }
    pub fn cycle(&self, seconds: f64) {
        self.sync_duration.observe(seconds);
    }
    pub fn pruned(&self, hashes: u64, degraded: u64) {
        self.pruned_hashes.inc_by(hashes);
        self.degraded.inc_by(degraded);
    }
    pub fn replay_gone(&self) {
        self.gone.inc();
    }
    pub fn replayed(&self, count: u64) {
        self.transfers.inc_by(count);
        self.invalidate();
    }
    pub fn replay_status(&self, value: &serde_json::Value) {
        let sample = |key: &str| value[key].as_f64().unwrap_or(f64::NAN);
        for state in ["pending", "blocked", "retrying", "stopped"] {
            self.replay_jobs
                .with_label_values(&[state])
                .set(sample(state));
        }
        self.replay_partial.set(sample("partial"));
        self.replay_lag.set(sample("lag_blocks"));
        self.replay_oldest.set(sample("oldest_seconds"));
    }
    pub fn finality(&self, verdict: &'static str, promoted: bool) {
        self.finality_verdicts.with_label_values(&[verdict]).inc();
        if promoted {
            self.promotions.inc();
        }
    }
    pub fn pending_poll(&self, result: &'static str) {
        if result != "ok" {
            self.pending_errors.inc();
        }
    }
    pub fn pending_snapshot(
        &self,
        configured: usize,
        reachable: usize,
        count: usize,
        seconds: f64,
    ) {
        self.pending_configured.set(configured as f64);
        self.pending_reachable.set(reachable as f64);
        self.pending_count.set(count as f64);
        self.pending_duration.set(seconds);
    }
    pub(crate) fn request(&self, endpoint: &str, method: &str, status: u16, seconds: f64) {
        self.http_duration
            .with_label_values(&[endpoint, method, &status.to_string()])
            .observe(seconds);
    }
    pub(crate) fn wake_delay(&self, seconds: f64) {
        self.loop_lag.observe(seconds);
    }
    pub(crate) fn update_chain_rate(&self, end: Option<i64>, rate: Option<f64>) {
        self.chain_window_end
            .set(end.map_or(f64::NAN, |ts| ts as f64 / 1000.));
        self.chain_tps.set(rate.unwrap_or(f64::NAN));
    }
    pub(crate) fn indexing_rate(&self) -> f64 {
        self.commits
            .lock()
            .expect("throughput lock")
            .rate(self.start.elapsed().as_secs())
    }
    pub fn encode(&self) -> prometheus::Result<String> {
        self.index_tps.set(self.indexing_rate());
        let families = self.registry.gather();
        #[cfg(target_os = "linux")]
        let families = {
            let mut families = families;
            families.extend(self.process.collect());
            families
        };
        TextEncoder::new().encode_to_string(&families)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn indexing_tps_expires_and_coalesces_commits() {
        let mut window = Commits::default();
        window.add(7, 50);
        window.add(7, 10);
        window.add(66, 120);
        assert_eq!(window.0.len(), 2);
        assert_eq!(window.rate(66), 3.0);
        assert_eq!(window.rate(67), 2.0);
        assert_eq!(window.rate(126), 0.0);
    }
    #[test]
    fn failed_node_read_preserves_last_observation() {
        let m = Metrics::default();
        m.set_sync(7, 5);
        m.set_unreachable();
        let s = m.observation();
        assert!(!s.reachable);
        assert_eq!(s.tip, Some(7));
        assert!(m.encode().unwrap().contains("indexer_sync_lag_blocks NaN"));
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn exports_standard_linux_process_metrics() {
        let scrape = Metrics::default().encode().unwrap();
        assert!(scrape.contains("\nprocess_resident_memory_bytes "));
        assert!(scrape.contains("\nprocess_cpu_seconds_total "));
    }
}
