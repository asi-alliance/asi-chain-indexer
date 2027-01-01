mod alerts;
mod api;
mod cli;
mod config;
mod coverage;
mod metrics;
mod migrate;
mod node;
mod pending;
mod replay;
mod schema;
mod storage;
mod sync;
mod tasks;
mod trace;

use anyhow::{Context, Result, ensure};
use config::{Config, enabled, setting};
use sqlx::{Connection, PgConnection, postgres::PgPoolOptions};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{task::JoinSet, time::sleep};
use tracing_subscriber::EnvFilter;
fn median(samples: &[i64]) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let middle = sorted.len() / 2;
    (sorted[(sorted.len() - 1) / 2] as f64 + sorted[middle] as f64) / 2.
}
fn lagging(samples: &[i64], limit: i64, ratio: f64) -> bool {
    if samples.len() < 2 || samples.iter().any(|&v| v <= limit) {
        return false;
    }
    let (older, recent) = samples.split_at(samples.len() / 2);
    median(recent) > median(older) * ratio
}
async fn watch_writer(mut connection: PgConnection) -> Result<()> {
    loop {
        sleep(Duration::from_secs(2)).await;
        sqlx::query("SELECT 1")
            .execute(&mut connection)
            .await
            .context("writer lock session lost")?;
    }
}
async fn shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {r=tokio::signal::ctrl_c()=>r?,_=term.recv()=>{}}
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
#[tokio::main]
async fn main() -> Result<()> {
    let command = cli::command(std::env::args().skip(1))?;
    if command == cli::Command::Help {
        println!("{}", cli::USAGE);
        return Ok(());
    }
    if command == cli::Command::Health {
        if !enabled("ENABLE_HEALTH_CHECK", true)? && !enabled("ENABLE_METRICS", true)? {
            return Ok(());
        }
        let port = setting("MONITORING_PORT", 9090u16)?;
        reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await?
            .error_for_status()?;
        return Ok(());
    }
    let level = setting("LOG_LEVEL", "info".to_string())?.to_lowercase();
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("warn,asi_chain_indexer={level}")));
    if setting("LOG_FORMAT", "json".to_owned())? == "json" {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
    if let cli::Command::Migrate(action) = &command {
        return migrate::run(*action).await;
    }
    let alerts = if matches!(command, cli::Command::Serve(_)) {
        alerts::Alerts::from_env()?
    } else {
        alerts::Alerts::disabled()
    };
    let result = run(command, alerts.clone()).await;
    if let Err(e) = &result {
        let (kind, description) = match e.downcast_ref::<StartupFailure>() {
            Some(StartupFailure::Database) => (
                "database_unreachable",
                "Could not establish the Indexer database connection",
            ),
            Some(StartupFailure::Node) => (
                "node_unreachable",
                "Observer did not answer the startup status request",
            ),
            None => ("indexer_stopped", "Indexer stopped after a fatal error"),
        };
        alerts.notify_and_wait(kind, description).await;
    }
    result
}
#[derive(Debug)]
enum StartupFailure {
    Database,
    Node,
}
impl std::fmt::Display for StartupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Database => "database connection failed",
            Self::Node => "observer startup probe failed",
        })
    }
}
async fn run(command: cli::Command, alerts: alerts::Alerts) -> Result<()> {
    let mut cfg = Config::from_env()?;
    if let cli::Command::Serve(Some(height)) = command {
        cfg.start = height;
    }
    let pool = PgPoolOptions::new()
        .max_connections(cfg.pool_size)
        .acquire_timeout(cfg.pool_timeout)
        .connect(&cfg.database)
        .await
        .context(StartupFailure::Database)?;
    if let cli::Command::Requeue(hash) = &command {
        return replay::requeue(&pool, hash).await;
    }
    // Hold a dedicated session for the lifetime of the writer (outside the reader pool).
    let mut lock = PgConnection::connect(&cfg.database)
        .await
        .context(StartupFailure::Database)?;
    ensure!(
        matches!(command, cli::Command::Finality { .. })
            || sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(14852,703)")
                .fetch_one(&mut lock)
                .await?,
        "another standalone indexer owns this database"
    );
    schema::validate(&mut lock).await?;
    let queued = cfg.replay.workers > 0 && matches!(command, cli::Command::Serve(_));
    if !queued && !matches!(command, cli::Command::Finality { .. }) {
        replay::ensure_drained(&pool).await?;
    }
    let metrics = Arc::new(metrics::Metrics::default());
    let db = storage::Store::new(
        pool.clone(),
        cfg.decimals as i32,
        cfg.start,
        metrics.clone(),
    )
    .with_transfer_extraction(cfg.transfers)
    .with_replay_queue(queued);
    if command == cli::Command::BackfillIntents {
        let result = tokio::select! {
            result = db.backfill_transfer_intents() => result.map(|transfers| {
                tracing::info!(transfers, "unverified transfer backfill complete");
            }),
            lost = watch_writer(lock) => lost,
        };
        return result;
    }
    alerts.attach_store(db.clone());
    ensure!(
        !matches!(command, cli::Command::Serve(_))
            || !cfg.transfers
            || db
                .state("native_transfer_backfill_required")
                .await?
                .as_deref()
                != Some("1"),
        "native transfer backfill is required before startup"
    );
    let node = node::NodeClient::new(
        &cfg.host,
        cfg.grpc,
        cfg.http,
        &cfg.protocol,
        cfg.timeout,
        cfg.grpc_limit,
    )?
    .with_metrics(metrics.clone());
    node.status().await.context(StartupFailure::Node)?;
    node.require_native_precision(cfg.decimals).await?;
    let services = tasks::Tasks {
        cfg: cfg.clone(),
        node: node.clone(),
        db: db.clone(),
        metrics: metrics.clone(),
        alerts: alerts.clone(),
    };
    if let cli::Command::Finality {
        from,
        to,
        batch,
        dry_run,
    } = command
    {
        return services.backfill(from, to, batch, dry_run).await;
    }
    let mut writer = sync::Sync::new(db, node.clone(), metrics.clone(), cfg.clone()).await?;
    if command == cli::Command::Repair {
        return tokio::select! {result=writer.repair_history()=>result, lost=watch_writer(lock)=>lost};
    }
    let mut jobs: JoinSet<Result<()>> = JoinSet::new();
    let diagnostics = (cfg.pending_diagnostics && !cfg.pending_nodes.is_empty())
        .then(pending::Diagnostics::default);
    if queued {
        jobs.spawn(replay::run(
            services.db.clone(),
            node.clone(),
            metrics.clone(),
            cfg.replay,
        ));
    }
    if enabled("ENABLE_HEALTH_CHECK", true)? || enabled("ENABLE_METRICS", true)? {
        let app = api::router(
            pool.clone(),
            node,
            metrics.clone(),
            &cfg,
            diagnostics.clone(),
        )?;
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", cfg.listen)).await?;
        jobs.spawn(async move {
            axum::serve(listener, app).await?;
            Ok(())
        });
    }
    for recent in [true, false] {
        let task = services.clone();
        jobs.spawn(async move { task.finality(recent).await });
    }
    let task = services.clone();
    jobs.spawn(async move { task.observe().await });
    let task = services.clone();
    jobs.spawn(async move { task.pending(diagnostics).await });
    jobs.spawn(watch_writer(lock));
    let pages = setting("SYNC_CATCH_UP_PAGES", 4usize)?;
    ensure!(
        (1..=16).contains(&pages),
        "SYNC_CATCH_UP_PAGES must be between 1 and 16"
    );
    metrics.set_running(true);
    tracing::info!(profile=%cfg.protocol,start=writer.store.start_height,configured_start=cfg.start,"standalone indexer started");
    jobs.spawn(sync_loop(writer, services, pages, Instant::now, sleep));
    let outcome = tokio::select! {
        signal=shutdown()=>signal,
        finished=jobs.join_next()=> match finished {
            Some(Ok(Err(error)))=>Err(error),
            Some(Err(error))=>Err(error.into()),
            _=>Err(anyhow::anyhow!("indexer task exited unexpectedly"))
        }
    };
    metrics.set_running(false);
    jobs.abort_all();
    while jobs.join_next().await.is_some() {}
    outcome?;
    pool.close().await;
    Ok(())
}

// Count both stale dependencies and dense sibling pages. Stop probing as
// soon as the queue exceeds one batch. A failed probe keeps the idle pace.
async fn replay_has_capacity(db: &storage::Store, cursor: i64, batch: i64) -> bool {
    if db.replay_wake.is_none() {
        return true;
    }
    let result = sqlx::query_scalar(
        "SELECT count(*) <= $2 AND count(*) FILTER (
             WHERE block_number <= $1 OR state <> 'pending' OR attempts > 0) = 0
         FROM (SELECT block_number,state,attempts FROM transfer_replay_jobs LIMIT $3) jobs",
    )
    .bind(cursor - batch)
    .bind(batch)
    .bind(batch.saturating_add(1))
    .fetch_one(&db.pool)
    .await;
    result.unwrap_or_else(|error| {
        tracing::warn!(%error, "could not check transfer backlog, keeping idle delay");
        false
    })
}

async fn sync_loop<F: Future<Output = ()>>(
    mut writer: sync::Sync,
    services: tasks::Tasks,
    pages: usize,
    now: impl Fn() -> Instant,
    mut wait: impl FnMut(Duration) -> F,
) -> Result<()> {
    let cfg = &services.cfg;
    let stall = setting("SYNC_STALL_THRESHOLD", 3usize)?;
    let stuck = setting("CURSOR_STUCK_CYCLES", 3usize)?;
    let outage = setting("NODE_UNREACHABLE_CYCLES", 3usize)?;
    let lag_max = setting("LAG_ALERT_BLOCKS", 500i64)?;
    let lag_cycles = setting("LAG_ALERT_CYCLES", 60usize)?;
    let recovery_ratio = setting("LAG_RECOVERY_RATIO", 0.9f64)?;
    ensure!(
        lag_cycles >= 2
            && recovery_ratio > 0.0
            && recovery_ratio <= 1.0
            && stall > 0
            && stuck > 0
            && outage > 0,
        "invalid sync alert thresholds"
    );
    let (mut epoch, mut stats, mut verified) = (0, 0, None);
    let (mut failures, mut offline, mut stuck_cycles, mut previous) =
        (0usize, 0usize, 0usize, None);
    let mut lag = std::collections::VecDeque::new();
    let maintenance_period = Duration::from_secs_f64(setting("MAINTENANCE_INTERVAL", 60.0f64)?);
    ensure!(
        maintenance_period.as_secs_f64() >= 1.0,
        "MAINTENANCE_INTERVAL must be at least 1 second"
    );
    // A recovery pass can return success before reaching its page end.
    // Remember the durable boundary separately from the alert history.
    let mut before = services.db.cursor().await.ok();
    let mut consecutive = 0;
    let mut maintained: Option<(Option<i64>, Instant)> = None;
    loop {
        let start = Instant::now();
        match writer.cycle().await {
            Ok(()) => {
                failures = 0;
            }
            Err(e) if e.is::<node::ReplayHistoryGone>() => {
                services.metrics.replay_gone();
                return Err(e);
            }
            Err(e) if e.is::<sync::StartUnavailable>() => return Err(e),
            Err(e) => {
                failures += 1;
                tracing::warn!(error=%format!("{e:#}"),"sync retry");
                if failures >= stall {
                    services.alerts.notify_with_context(
                        "sync_stalled",
                        "Consecutive block sync cycles failed",
                        vec![("consecutive_failures", failures.to_string())],
                    );
                }
            }
        }
        let observation = services.metrics.observation();
        let after = services.db.cursor().await.ok();
        let cursor_now = after.flatten();
        if observation.reachable {
            offline = 0;
        } else {
            offline += 1;
            if offline >= outage {
                services.alerts.notify_with_context(
                    "node_unreachable",
                    "Observer did not return its finalized block",
                    vec![("cycles", offline.to_string())],
                );
            }
        }
        if observation.reachable
            && let (Some(height), Some(tip)) = (cursor_now, observation.tip)
        {
            if height < tip && Some(height) == previous {
                stuck_cycles += 1;
                if stuck_cycles >= stuck {
                    services.alerts.notify_with_context(
                        "blocks_stuck",
                        "Indexed height has stopped advancing",
                        vec![
                            ("stuck_after_block", height.to_string()),
                            ("cycles", stuck_cycles.to_string()),
                        ],
                    );
                }
            } else {
                stuck_cycles = 0;
            }
            previous = Some(height);
            lag.push_back((tip - height).max(0));
            if lag.len() > lag_cycles {
                lag.pop_front();
            }
            if lag.len() == lag_cycles && lagging(lag.make_contiguous(), lag_max, recovery_ratio) {
                services.alerts.notify_with_context(
                    "sync_falling_behind",
                    "Indexer lag remains above the configured limit",
                    vec![
                        ("lag_blocks", (tip - height).to_string()),
                        ("cycles", lag_cycles.to_string()),
                    ],
                );
            }
        }
        let due = maintained.is_none_or(|(height, at)| {
            let elapsed = now().duration_since(at);
            elapsed >= cfg.interval && (height != cursor_now || elapsed >= maintenance_period)
        });
        if due {
            match services
                .maintenance(&mut epoch, &mut stats, &mut verified, writer.observed_tip())
                .await
            {
                Ok(()) => maintained = Some((cursor_now, now())),
                Err(e) => {
                    tracing::warn!(error=%format!("{e:#}"),"maintenance retry");
                    maintained = None;
                }
            }
        }
        consecutive += 1;
        let mut delay = cfg.interval;
        if failures == 0
            && observation.reachable
            && maintained.is_some()
            && consecutive < pages
            && let (Some(old), Some(cursor), Some(tip)) = (before, cursor_now, observation.tip)
            && cursor < tip
            && cursor.checked_sub(old.unwrap_or(writer.store.start_height - 1)) == Some(cfg.batch)
            && replay_has_capacity(&services.db, cursor, cfg.batch).await
        {
            delay = delay.min(Duration::from_millis(100));
        } else {
            consecutive = 0;
        }
        before = after;
        services.metrics.cycle(start.elapsed().as_secs_f64());
        wait(delay).await;
    }
}
