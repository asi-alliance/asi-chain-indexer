//! Run this module unchanged on both sides of the scheduler migration.
use super::*;
use crate::{config::Config, migrate};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "set INDEXER_BACKLOG_BENCH=1 with disposable PostgreSQL and pg_stat_statements"]
async fn replay_backlog_benchmark() -> Result<()> {
    if std::env::var("INDEXER_BACKLOG_BENCH").as_deref() != Ok("1") {
        return Ok(());
    }
    for n in [1_000, 20_000, 100_000] {
        with_database(async |pool| polls(pool, n).await).await?;
    }
    for workers in [1, 4] {
        with_database(async |pool| recovery(pool, workers).await).await?;
    }
    Ok(())
}

async fn temp_blocks(pool: &PgPool) -> Result<(i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT coalesce(sum(temp_blks_read),0)::bigint, coalesce(sum(temp_blks_written),0)::bigint
         FROM pg_stat_statements WHERE dbid=(SELECT oid FROM pg_database WHERE datname=current_database())",
    )
    .fetch_one(pool)
    .await?)
}

async fn polls(pool: &PgPool, n: i64) -> Result<()> {
    migrate::migrator_through(migrate::BLOCK_DEPLOYMENT_COUNTS_VERSION)
        .run(pool)
        .await?;
    // Only the queue and DAG are measured. Omit unrelated height maintenance
    // and notifications while preparing the synthetic fixture.
    sqlx::raw_sql(&format!(
        "CREATE EXTENSION IF NOT EXISTS pg_stat_statements;
         ALTER TABLE blocks DISABLE TRIGGER block_height_upsert;
         ALTER TABLE blocks DISABLE TRIGGER new_block_notify;
         INSERT INTO blocks(block_hash,block_number,timestamp,proposer,finalization_status)
         SELECT i::text,i,i,'v','finalized' FROM generate_series(1,{n}) i;
         ALTER TABLE blocks ENABLE TRIGGER block_height_upsert;
         ALTER TABLE blocks ENABLE TRIGGER new_block_notify;
         INSERT INTO block_parents(block_hash,parent_hash)
         SELECT i::text,(i-1)::text FROM generate_series(2,{n}) i;
         INSERT INTO transfer_replay_jobs(block_hash,block_number,deploys,state,next_attempt)
         SELECT i::text,i,'[]',CASE WHEN i=1 THEN 'exhausted' ELSE 'pending' END,now()
         FROM generate_series(1,{n}) i;
         ANALYZE block_parents; ANALYZE transfer_replay_jobs"
    ))
    .execute(pool)
    .await?;
    migrate::migrator().run(pool).await?;
    sqlx::query("ANALYZE transfer_replay_jobs")
        .execute(pool)
        .await?;
    let db = Store::new(pool.clone(), 18, 0, Arc::default()).with_replay_queue(true);
    for kind in ["empty", "status", "sibling"] {
        if kind == "sibling" {
            db.index_block(&block("late", n, &[], vec![]), None, &HashSet::new())
                .await?;
        }
        let mut times = vec![];
        let mut before = (0, 0);
        for sample in 0..=5 {
            let start = Instant::now();
            if kind == "status" {
                let report = replay::status(pool).await?;
                ensure!(report["blocked"] == n - 1 && report["stopped"] == 1);
            } else {
                let ready = db.ready_replays(&[], 4).await?;
                ensure!(if kind == "empty" {
                    ready.is_empty()
                } else {
                    ready == ["late"]
                });
            }
            if sample == 0 {
                before = temp_blocks(pool).await?;
            } else {
                times.push(start.elapsed().as_secs_f64() * 1000.);
            }
        }
        let after = temp_blocks(pool).await?;
        times.sort_by(f64::total_cmp);
        eprintln!(
            "BACKLOG {n} {kind} median_ms={:.3} temp_read={} temp_written={}",
            times[2],
            after.0 - before.0,
            after.1 - before.1
        );
    }
    Ok(())
}

async fn recovery(pool: &PgPool, workers: usize) -> Result<()> {
    migrate::migrator().run(pool).await?;
    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
        .execute(pool)
        .await?;
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let metrics = Arc::new(Metrics::default());
    let store = Store::new(pool.clone(), 18, 0, metrics.clone()).with_replay_queue(true);
    // Four independent chains. Empty jobs run the real scheduler and ledger
    // transactions without fetching any reports.
    for i in 0..1024 {
        let hash = format!("job{i}");
        let parent = format!("job{}", i - 4);
        let parents = if i < 4 { vec![] } else { vec![parent.as_str()] };
        store
            .index_block(
                &block(&hash, i / 4 + 1, &parents, vec![]),
                None,
                &HashSet::new(),
            )
            .await?;
    }
    store.advance_cursor(256).await?;
    sqlx::query("UPDATE transfer_replay_jobs SET state='exhausted' WHERE block_number=1")
        .execute(&pool)
        .await?;
    let mut cfg = Config::from_env()?;
    cfg.replay = Settings::new(workers, 131072, 2, 1 << 20)?;
    let (node, observer) = observer(Arc::default()).await?;
    let app = crate::api::router(pool.clone(), node.clone(), metrics.clone(), &cfg, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/status", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let client = reqwest::Client::builder().no_proxy().build()?;
    for i in 0..4 {
        replay::requeue(&pool, &format!("job{i}")).await?;
    }
    let start = Instant::now();
    let worker = tokio::spawn(replay::run(store, node, metrics, cfg.replay));
    let samples = timeout(Duration::from_secs(60), async {
        let mut times = vec![];
        loop {
            let now = Instant::now();
            let status: Value = client
                .get(&url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            times.push(now.elapsed().as_secs_f64() * 1000.);
            let summary = &status["transfer_replay"];
            ensure!(summary["stopped"] == 0, "{summary}");
            if summary["pending"] == 0 {
                ensure!(summary["complete_through"] == 256);
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(times)
    })
    .await;
    let rate = 1024. / start.elapsed().as_secs_f64();
    worker.abort();
    server.abort();
    observer.abort();
    let mut times = samples??;
    times.sort_by(f64::total_cmp);
    let p95 = times[(times.len() * 95).div_ceil(100) - 1];
    let (enqueue, ack): (f64, f64) = sqlx::query_as(
        "SELECT max(mean_exec_time) FILTER (WHERE query LIKE 'INSERT INTO transfer_replay_jobs%'),
                max(mean_exec_time) FILTER (WHERE query LIKE 'DELETE FROM transfer_replay_jobs%')
         FROM pg_stat_statements WHERE dbid=(SELECT oid FROM pg_database WHERE datname=current_database())",
    ).fetch_one(&pool).await?;
    eprintln!(
        "BACKLOG workers={workers} jobs_s={rate:.1} reads={} p95_ms={p95:.3} enqueue_ms={enqueue:.4} ack_ms={ack:.4}",
        times.len()
    );
    pool.close().await;
    Ok(())
}
