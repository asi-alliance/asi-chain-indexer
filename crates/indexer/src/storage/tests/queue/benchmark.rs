//! Run one release process per sample to isolate the process high-water mark.
use super::*;
use crate::{api, config::Config};
use std::sync::atomic::AtomicBool;

const GROUPS: usize = 32;
const WIDTH: usize = 16;

fn load() -> Corpus {
    let mut rows = vec![];
    for group in 0..GROUPS {
        let height = group as i64 * 3 + 1;
        let mut branches = vec![];
        for i in 0..WIDTH {
            let hash = format!("g{group}s{i}");
            let id = format!("d{group}s{i}");
            let mut events = match i {
                0 => vec![call()],
                1..=8 => vec![call(), response(true)],
                _ => vec![],
            };
            // Non-transfer events model a larger mixed trace.
            events.push(json!({"Comm":{"consume":{"channels":[]},"padding":"x".repeat(8192)}}));
            let wire = String::from_utf8(report(&hash, &id, events))
                .unwrap()
                .replace("\"result\"", &format!("\"result-{group}-{i}\""))
                .into_bytes();
            rows.push((block(&hash, height, &["root"], vec![deploy(&id)]), wire));
            branches.push(hash);
        }
        let hash = format!("later{group}");
        let id = format!("finish{group}");
        let wire = String::from_utf8(report(&hash, &id, vec![response(true)]))
            .unwrap()
            .replace("\"result\"", &format!("\"result-{group}-0\""))
            .into_bytes();
        rows.push((
            block(&hash, height + 1, &[&branches[0]], vec![deploy(&id)]),
            wire,
        ));
        branches[0] = hash;
        let parents = branches.iter().map(String::as_str).collect::<Vec<_>>();
        rows.push((
            block(&format!("merge{group}"), height + 2, &parents, vec![]),
            vec![],
        ));
    }
    rows
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "set INDEXER_REPLAY_BENCH=1 with disposable PostgreSQL and pg_stat_statements"]
async fn mixed_replay_load() -> Result<()> {
    if std::env::var("INDEXER_REPLAY_BENCH").as_deref() != Ok("1") {
        return Ok(());
    }
    with_database(bench).await
}

async fn statements(pool: &PgPool) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT coalesce(sum(calls),0)::bigint FROM pg_stat_statements
        WHERE dbid=(SELECT oid FROM pg_database WHERE datname=current_database())",
    )
    .fetch_one(pool)
    .await?)
}

async fn bench(pool: &PgPool) -> Result<()> {
    crate::migrate::migrator().run(pool).await?;
    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
        .execute(pool)
        .await?;
    let cfg = Config::from_env()?;
    let n = cfg.replay.workers;
    let period = crate::config::setting("INDEXER_REPLAY_PERIOD_MS", 0u64)?;
    let rows = load();
    let data = source(&rows, Duration::from_millis(8));
    let (node, observer) = observer(data.clone()).await?;
    let metrics = Arc::new(Metrics::default());
    let node = node.with_metrics(metrics.clone());
    let store = Store::new(pool.clone(), 18, 0, metrics.clone()).with_replay_queue(n > 0);
    store
        .index_block(&block("root", 0, &[], vec![]), None, &HashSet::new())
        .await?;
    store.advance_cursor(0).await?;
    let app = api::router(pool.clone(), node.clone(), metrics.clone(), &cfg, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/api/blocks?limit=5", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let worker = (n > 0).then(|| {
        tokio::spawn(replay::run(
            store.clone(),
            node.clone(),
            metrics.clone(),
            cfg.replay,
        ))
    });
    let before = statements(pool).await?;
    let finished = Arc::new(AtomicBool::new(false));
    let mut readers = tokio::task::JoinSet::new();
    for _ in 0..2 {
        let url = endpoint.clone();
        let done = finished.clone();
        let client = reqwest::Client::builder().no_proxy().build()?;
        readers.spawn(async move {
            let mut times = vec![];
            while !done.load(Ordering::Acquire) {
                let t = Instant::now();
                client
                    .get(&url)
                    .send()
                    .await?
                    .error_for_status()?
                    .bytes()
                    .await?;
                times.push(t.elapsed().as_secs_f64() * 1000.);
                sleep(Duration::from_millis(20)).await;
            }
            Ok::<_, anyhow::Error>(times)
        });
    }
    let final_height = (GROUPS * 3) as i64;
    let sampler = pool.clone();
    let start = Instant::now();
    let sample = tokio::spawn(async move {
        let mut samples = vec![];
        loop {
            let status = replay::status(&sampler).await?;
            ensure!(status["stopped"] == 0, "{status}");
            let elapsed = start.elapsed().as_millis() as u64;
            let offered = elapsed
                .checked_div(period)
                .map_or(final_height, |i| ((i as i64 + 1) * 3).min(final_height));
            let blocks = status["height"].as_i64().unwrap();
            let transfers = status["complete_through"].as_i64().unwrap();
            samples.push([
                elapsed as i64,
                (offered - blocks).max(0),
                (offered - transfers).max(0),
                status["pending"].as_i64().unwrap(),
            ]);
            if transfers == final_height {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(samples)
    });
    let mut cursor = 0;
    for (group, items) in rows.chunks(WIDTH + 2).enumerate() {
        let due = Duration::from_millis(period * group as u64);
        if due > start.elapsed() {
            sleep(due.saturating_sub(start.elapsed())).await;
        }
        for (i, (body, _)) in items.iter().enumerate() {
            let hash = required(&body["blockInfo"], "blockHash")?;
            let trace = if n == 0 && i <= WIDTH {
                Some(node.trace_bytes(hash, cfg.trace_limit).await?)
            } else {
                None
            };
            let outcome = store.index_block(body, trace, &HashSet::new()).await?;
            metrics.committed(1, outcome.deploys, outcome.transfers);
            if i >= WIDTH - 1 {
                cursor += 1;
                store.advance_cursor(cursor).await?;
            }
        }
    }
    let block_s = start.elapsed().as_secs_f64();
    let samples = timeout(Duration::from_secs(120), sample).await???;
    let total_s = start.elapsed().as_secs_f64();
    finished.store(true, Ordering::Release);
    if let Some(task) = worker {
        task.abort();
        let _ = task.await;
    }
    let mut reads = vec![];
    while let Some(t) = readers.join_next().await {
        reads.extend(t??);
    }
    reads.sort_by(f64::total_cmp);
    server.abort();
    observer.abort();
    let statements_per_block = (statements(pool).await? - before) as f64 / rows.len() as f64;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM transfers WHERE block_number>0")
        .fetch_one(pool)
        .await?;
    ensure!(count == 9 * GROUPS as i64);
    let status = std::fs::read_to_string("/proc/self/status")?;
    let peak = status
        .lines()
        .find(|line| line.starts_with("VmHWM:"))
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()?;
    let p95 = reads[(reads.len() * 95).div_ceil(100) - 1];
    // Isolate extraction cost from observer and PostgreSQL wait times. Do
    // this after recording elapsed time, statements and the high-water mark.
    let mut decode_us = Vec::new();
    for (body, wire) in &rows {
        if wire.is_empty() {
            continue;
        }
        let hash = required(&body["blockInfo"], "blockHash")?;
        let id = required(&body["deploys"][0], "sig")?;
        let started = Instant::now();
        std::hint::black_box(crate::trace::decode(Profile::Uint256, wire, hash, &[id])?);
        decode_us.push(started.elapsed().as_secs_f64() * 1e6);
    }
    decode_us.sort_by(f64::total_cmp);
    let mut worst = [0i64; 3];
    for row in &samples {
        for i in 0..3 {
            worst[i] = worst[i].max(row[i + 1]);
        }
    }
    eprintln!(
        "BENCH {}",
        json!({"workers":n,"period_ms":period,"block_seconds":block_s,"total_seconds":total_s,
        "blocks_min":rows.len() as f64*60./block_s,"deploys_s":(GROUPS*(WIDTH+1)) as f64/block_s,
        "transfers_s":count as f64/total_s,"api_p95_ms":p95,"reads":reads.len(),
        "sql_per_block":statements_per_block,"rss_kib":peak,"trace_bytes":data.bytes.load(Ordering::SeqCst),
        "decode_us_per_block":decode_us.iter().sum::<f64>() / rows.len() as f64,
        "decode_us_p95":decode_us[(decode_us.len() * 95).div_ceil(100) - 1],
        "requests_peak":data.peak.load(Ordering::SeqCst),"worst":worst,"samples":samples})
    );
    Ok(())
}
