use super::*;
use crate::{api, config::Config};
use std::time::Duration;

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn invalid_replay_never_waits_for_a_connection_or_lock() -> Result<()> {
    with_database(check_retry).await
}

async fn check_retry(pool: &PgPool) -> Result<()> {
    crate::migrate::migrator().run(pool).await?;
    let metrics = Arc::new(Metrics::default());
    let store = Store::new(pool.clone(), 18, 0, metrics.clone());
    let allowed = HashSet::new();
    let body = block("retry", 1, &[], vec![deploy("d")]);
    let valid = report("retry", "d", vec![call(), response(true)]);
    let mut unmarked: Value = serde_json::from_slice(&valid)?;
    unmarked["report"]["deploys"][0]["report"][0]["phase"] = Value::Null;
    {
        let _full = [
            pool.acquire().await?,
            pool.acquire().await?,
            pool.acquire().await?,
        ];
        for (bad, expected) in [
            (b"{".to_vec(), "invalid replay envelope"),
            (report("other", "d", vec![]), "block hash mismatch"),
            (report("retry", "other", vec![]), "set or order mismatch"),
            (serde_json::to_vec(&unmarked)?, "phase-marked"),
        ] {
            let error = tokio::time::timeout(
                Duration::from_secs(2),
                store.index_block(&body, Some(bad), &allowed),
            )
            .await?
            .unwrap_err();
            ensure!(error.to_string().contains(expected), "{error}");
        }
    }
    let failed = metrics.replay();
    ensure!(failed.decode_failed == Some(true));
    ensure!(failed.pool_wait_seconds.is_none() && failed.transaction_seconds.is_none());
    ensure!(!store.has_block("retry").await? && store.cursor().await?.is_none());
    let mut probe = pool.begin().await?;
    let free: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended('retry', 14852))")
            .fetch_one(&mut *probe)
            .await?;
    ensure!(free);
    probe.rollback().await?;

    let out = store
        .index_block(&body, Some(valid.clone()), &allowed)
        .await?;
    ensure!(out.inserted && out.transfers == 1);
    let ok = metrics.replay();
    ensure!(ok.decode_failed == Some(false));
    ensure!(ok.pool_wait_seconds.is_some() && ok.transaction_seconds.is_some());
    for (candidate, expected) in [
        (
            block("absent", 1, &[], vec![deploy("d")]),
            "repair requires an indexed block",
        ),
        (
            block("retry", 2, &[], vec![deploy("d")]),
            "replay block identity differs",
        ),
        (
            block("retry", 1, &["wrong"], vec![deploy("d")]),
            "replay DAG parent edges differ",
        ),
    ] {
        for invalid in [None, Some(b"{".to_vec())] {
            let err = store
                .repair_block(&candidate, invalid, &allowed)
                .await
                .unwrap_err();
            ensure!(err.to_string().contains(expected), "{err}");
        }
    }
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('retry', 14852))")
        .execute(&mut *lock)
        .await?;
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        store.repair_block(&body, Some(b"{".to_vec()), &allowed),
    )
    .await?
    .unwrap_err();
    ensure!(err.to_string().contains("invalid replay envelope"));
    lock.rollback().await?;
    let scrape = metrics.encode()?;
    ensure!(scrape.contains("indexer_trace_decode_failures_total 5\n"));
    for (stage, count) in [
        ("trace_decode", 6),
        ("pool_wait", 1),
        ("transaction", 1),
        ("write", 1),
    ] {
        ensure!(scrape.contains(&format!(
            "indexer_block_stage_duration_seconds_count{{stage=\"{stage}\"}} {count}\n"
        )));
    }
    store.repair_block(&body, Some(valid), &allowed).await?;
    let raw: Vec<String> =
        sqlx::query_scalar("SELECT amount_dust::text FROM transfers WHERE deploy_id='d'")
            .fetch_all(pool)
            .await?;
    ensure!(raw == [MAX_UINT]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn oversized_trace_holds_the_cursor_until_sync_retries() -> Result<()> {
    with_database(check_oversized_sync).await
}

async fn check_oversized_sync(pool: &PgPool) -> Result<()> {
    use crate::{node, sync::Sync};
    use axum::routing::get;

    crate::migrate::migrator().run(pool).await?;
    let metrics = Arc::new(Metrics::default());
    let wire = report("h1", "d1", vec![call(), response(true)]);
    let limit = wire.len();
    let cfg = Config {
        start: 1,
        protocol: Profile::Classic,
        transfers: true,
        trace_limit: limit,
        delay: Duration::ZERO,
        ..Config::from_env()?
    };
    let store = Store::new(pool.clone(), 18, cfg.start, metrics.clone());
    let (grpc, observer) = node::sync_mock(Profile::Classic).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let requests = Arc::new(AtomicU64::new(0));
    let attempts = requests.clone();
    let app = api::uncached_reads(pool.clone(), metrics.clone(), cfg.clone())?.route(
        "/reporting/trace",
        get(move || {
            let mut response = wire.clone();
            let status = match attempts.fetch_add(1, Ordering::Relaxed) {
                0 => axum::http::StatusCode::NOT_IMPLEMENTED,
                1 => {
                    response.push(b' ');
                    axum::http::StatusCode::OK
                }
                _ => axum::http::StatusCode::OK,
            };
            async move { (status, response) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let client = reqwest::Client::builder().no_proxy().build()?;
    let status = async || -> Result<Value> {
        Ok(client
            .get(format!("http://{addr}/status"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    };
    let node = node::NodeClient::new(
        "127.0.0.1",
        grpc,
        addr.port(),
        Profile::Classic,
        Duration::from_secs(5),
        1024 * 1024,
    )?
    .with_metrics(metrics.clone());
    let mut sync = Sync::new(store, node, metrics, cfg).await?;
    let unsupported = sync.cycle().await.unwrap_err();
    ensure!(unsupported.is::<node::ReplayUnsupported>(), "{unsupported}");
    ensure!(sync.store.cursor().await?.is_none() && !sync.store.has_block("h1").await?);
    let error = sync.cycle().await.unwrap_err();
    ensure!(
        error.to_string().contains("TRACE_MAX_RESPONSE_BYTES"),
        "{error}"
    );
    ensure!(sync.store.cursor().await?.is_none() && !sync.store.has_block("h1").await?);
    let rejected = status().await?;
    ensure!(rejected["indexer"]["last_indexed_block"] == -1);
    ensure!(rejected["config"]["node_protocol_profile"] == "classic");
    ensure!(rejected["transfer_replay"]["enabled"] == true);
    ensure!(rejected["replay"]["oversized"] == true);
    ensure!(rejected["replay"]["trace_bytes"] == limit + 1);
    ensure!(rejected["replay"]["trace_decode_seconds"].is_null());

    sync.cycle().await?;
    ensure!(requests.load(Ordering::Relaxed) == 3);
    ensure!(sync.store.cursor().await? == Some(1) && sync.store.has_block("h1").await?);
    let retried = status().await?;
    ensure!(retried["indexer"]["last_indexed_block"] == 1);
    ensure!(retried["replay"]["oversized"] == false);
    ensure!(retried["replay"]["trace_bytes"] == limit);
    ensure!(retried["database"]["total_transfers"] == 1);
    server.abort();
    observer.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release benchmark with a local PostgreSQL role and loopback HTTP readers"]
async fn replay_under_pool_pressure() -> Result<()> {
    with_database(benchmark).await
}

async fn benchmark(pool: &PgPool) -> Result<()> {
    crate::migrate::migrator().run(pool).await?;
    let metrics = Arc::new(Metrics::default());
    let store = Store::new(pool.clone(), 18, 0, metrics.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let url = format!("{base}/api/blocks?limit=1");
    let cfg = Config::from_env()?;
    let limit = cfg.trace_limit;
    let app = api::uncached_reads(pool.clone(), metrics.clone(), cfg)?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let client = reqwest::Client::builder().no_proxy().build()?;
    client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    // Generate the wire one deployment at a time to keep the fixture out of peak RSS.
    let mut wire =
        br#"{"type":"block-traces-report","report":{"blockInfo":{"blockHash":"bench"},"deploys":["#
            .to_vec();
    let mut deploys = vec![];
    let event = json!({"Comm":{"consume":{"channels":[{"exprs":[{"expr_instance":{"GString":"ordinary"}}]}]},"produces":[]}});
    for i in 0..256 {
        let id = format!("d{i}");
        deploys.push(deploy(&id));
        if i > 0 {
            wire.push(b',');
        }
        let mut events = vec![event.clone(); 192];
        if i == 0 {
            events.extend([call(), response(true)]);
        }
        serde_json::to_writer(
            &mut wire,
            &json!({"deployInfo":{"sig":id},
            "report":[{"phase":"REPORT_PHASE_USER","events":events}]}),
        )?;
    }
    wire.extend_from_slice(b"]}}");
    ensure!(wire.len() > 4 * 1024 * 1024);
    let body = block("bench", 1, &[], deploys);

    // Saturate all three slots. Release just one for the writer and the API burst.
    let _busy = [pool.acquire().await?, pool.acquire().await?];
    let last = pool.acquire().await?;
    let reader = client.clone();
    let readers = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..20 {
            let request = reader.get(&url);
            requests.spawn(async move {
                let start = Instant::now();
                request.send().await?.error_for_status()?.bytes().await?;
                Ok::<_, reqwest::Error>(start.elapsed())
            });
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(last);
        let mut times = Vec::new();
        while let Some(sample) = requests.join_next().await {
            times.push(sample??);
        }
        times.sort();
        Ok::<_, anyhow::Error>(times[18])
    });
    let wire_bytes = wire.len();
    let result = store.index_block(&body, Some(wire), &HashSet::new()).await;
    let p95 = readers.await??;
    let out = result?;
    ensure!(out.inserted && out.deploys == 256 && out.transfers == 1);
    let peak = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))?
                .split_whitespace()
                .nth(1)?
                .parse::<u64>()
                .ok()
        });
    let status: Value = client
        .get(format!("{base}/status"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    server.abort();
    ensure!(status["config"]["trace_max_response_bytes"] == limit);
    for key in [
        "trace_decode_seconds",
        "pool_wait_seconds",
        "transaction_seconds",
    ] {
        ensure!(
            status["replay"][key].is_number(),
            "missing {key} in /status"
        );
    }
    eprintln!(
        "{}",
        json!({"wire_bytes":wire_bytes,"api_p95_ms":p95.as_secs_f64()*1000.,
        "peak_rss_kib":peak,"stages":metrics.replay()})
    );
    Ok(())
}
