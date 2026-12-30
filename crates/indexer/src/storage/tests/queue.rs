use super::*;
use crate::{
    metrics::Metrics,
    node::NodeClient,
    replay::{self, Settings},
};
use axum::{Router, extract::Query, http::StatusCode, routing::get};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    task::JoinHandle,
    time::{sleep, timeout},
};

type Corpus = Vec<(Value, Vec<u8>)>;

mod benchmark;

#[test]
fn worker_limit_respects_both_budgets() -> Result<()> {
    assert_eq!(Settings::new(0, 100, 1, 200)?.response_limit, 200);
    assert_eq!(Settings::new(3, 100, 1, 200)?.response_limit, 33);
    assert_eq!(Settings::new(2, 100, 1, 32)?.response_limit, 32);
    assert!(Settings::new(2, 1, 1, 32).is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn replay_rollback_owner_changes_and_history_gaps() -> Result<()> {
    with_database(check_replay_recovery).await
}

async fn check_replay_recovery(pool: &PgPool) -> Result<()> {
    crate::migrate::migrator().run(pool).await?;
    let db = Store::new(pool.clone(), 18, 0, Arc::new(Metrics::default())).with_replay_queue(true);
    let allowed = HashSet::new();
    let first = block("first", 1, &[], vec![deploy("d")]);
    let second = block("second", 1, &[], vec![deploy("d")]);
    sqlx::query("ALTER TABLE transfer_replay_jobs ADD CONSTRAINT stop_enqueue CHECK (block_hash <> 'first')")
            .execute(pool).await?;
    ensure!(db.index_block(&first, None, &allowed).await.is_err());
    ensure!(!db.has_block("first").await?);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM deployments")
        .fetch_one(pool)
        .await?;
    ensure!(count == 0);
    sqlx::query("ALTER TABLE transfer_replay_jobs DROP CONSTRAINT stop_enqueue")
        .execute(pool)
        .await?;
    db.index_block(&first, None, &allowed).await?;
    let complete = async |hash: &str| {
        let rows = db.replay_deploys(hash).await?;
        let events = crate::trace::decode(
            Profile::Uint256,
            &report(hash, "d", vec![call(), response(true)]),
            hash,
            &["d"],
        )?;
        db.publish_replay(hash, &rows, events).await
    };
    // Fail the last operation after all observations and movements were written.
    sqlx::raw_sql(
        "CREATE FUNCTION stop_ack() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN RAISE EXCEPTION 'interrupted'; END $$;
            CREATE TRIGGER interrupt BEFORE DELETE ON transfer_replay_jobs
            FOR EACH ROW EXECUTE FUNCTION stop_ack()",
    )
    .execute(pool)
    .await?;
    ensure!(complete("first").await.is_err());
    let count: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM native_transfer_calls)
            +(SELECT count(*) FROM native_transfer_results)+(SELECT count(*) FROM transfers)",
    )
    .fetch_one(pool)
    .await?;
    ensure!(count == 0 && db.ready_replays(&[], 1).await? == ["first"]);
    sqlx::query("DROP TRIGGER interrupt ON transfer_replay_jobs")
        .execute(pool)
        .await?;
    sqlx::query("SELECT public.refresh_network_metrics_buckets(1,300)")
        .execute(pool)
        .await?;
    let rollup = async || {
        sqlx::query_scalar::<_, i64>(
            "SELECT sum(transfers_count)::bigint FROM network_metrics_buckets",
        )
        .fetch_one(pool)
        .await
    };
    ensure!(complete("first").await? == 1);
    ensure!(rollup().await? == 1);
    db.index_block(&second, None, &allowed).await?;
    ensure!(rollup().await? == 0);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM transfers")
        .fetch_one(pool)
        .await?;
    ensure!(count == 0, "the previous owner's transfer leaked");
    ensure!(complete("second").await? == 1);
    ensure!(rollup().await? == 1);
    for hash in ["older", "newer"] {
        db.index_block(&block(hash, 1, &[], vec![deploy("d")]), None, &allowed)
            .await?;
    }
    ensure!(complete("newer").await? == 1 && complete("older").await? == 0);
    let owners: Vec<String> = sqlx::query_scalar("SELECT block_hash FROM transfers")
        .fetch_all(pool)
        .await?;
    ensure!(owners == ["newer"]);
    db.advance_cursor(6).await?;
    replay::mark_gap(pool, "transfer_gap_from", 4).await?;
    replay::mark_gap(pool, "transfer_gap_from", 5).await?;
    let status = replay::status(pool).await?;
    ensure!(status["lag_blocks"] == 0 && status["complete_through"] == 3);
    Store::new(pool.clone(), 18, 0, Arc::new(Metrics::default()))
        .with_transfer_extraction(false)
        .index_block(
            &block("fallback", 2, &[], vec![deploy("plain")]),
            None,
            &allowed,
        )
        .await?;
    let status = replay::status(pool).await?;
    ensure!(status["complete_through"] == 1 && status["unverified_from"] == 2);
    replay::finish_repair(pool, false).await?;
    ensure!(replay::status(pool).await?["complete_through"] == 3);
    Store::new(pool.clone(), 18, 0, Arc::new(Metrics::default()))
        .with_transfer_extraction(false)
        .index_block(
            &block("empty-merge", 2, &["first", "second"], vec![]),
            None,
            &allowed,
        )
        .await?;
    ensure!(replay::status(pool).await?["unverified_from"] == 2);
    replay::finish_repair(pool, true).await?;
    let status = replay::status(pool).await?;
    ensure!(
        status["unverified_from"].is_null()
            && status["gap_from"] == 0
            && status["complete_through"] == -1
    );
    Ok(())
}

#[derive(Default)]
struct Observer {
    reports: HashMap<String, Vec<u8>>,
    active: AtomicU64,
    peak: AtomicU64,
    bytes: AtomicU64,
    fault: AtomicU64,
    delay: Duration,
}

async fn observer(data: Arc<Observer>) -> Result<(NodeClient, JoinHandle<()>)> {
    observer_for(data, Profile::Uint256).await
}

async fn observer_for(
    data: Arc<Observer>,
    profile: Profile,
) -> Result<(NodeClient, JoinHandle<()>)> {
    let route = get(move |Query(params): Query<HashMap<String, String>>| {
        let data = data.clone();
        async move {
            let hash = &params["blockHash"];
            let active = data.active.fetch_add(1, Ordering::SeqCst) + 1;
            data.peak.fetch_max(active, Ordering::SeqCst);
            sleep(data.delay).await;
            let response = match (hash.as_str(), data.fault.load(Ordering::SeqCst)) {
                ("a", 1) => (StatusCode::SERVICE_UNAVAILABLE, vec![]),
                ("a", 2) => (StatusCode::OK, vec![0; 65537]),
                ("a", 3) => (StatusCode::GONE, vec![]),
                ("a", 4) => (StatusCode::OK, b"{}".to_vec()),
                ("a", 5) => (StatusCode::NOT_IMPLEMENTED, vec![]),
                _ => (StatusCode::OK, data.reports[hash].clone()),
            };
            data.bytes
                .fetch_add(response.1.len() as u64, Ordering::SeqCst);
            data.active.fetch_sub(1, Ordering::SeqCst);
            response
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let app = Router::new().route("/reporting/trace", route);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Ok((
        NodeClient::new(
            "127.0.0.1",
            port,
            port,
            profile,
            Duration::from_secs(3),
            1024,
        )?,
        server,
    ))
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn canary_unsupported_replay_stays_incomplete_until_requeue() -> Result<()> {
    with_database(async |pool| {
        crate::migrate::migrator().run(pool).await?;
        let metrics = Arc::new(Metrics::default());
        let db = Store::new(pool.clone(), 18, 0, metrics.clone())
            .with_profile(Profile::CaCanary)
            .with_replay_queue(true);
        let mut body = block("a", 1, &["root"], vec![deploy("d")]);
        body["blockInfo"]["version"] = json!(7);
        let wire = report("a", "d", vec![wallet_call(), response(true)]);
        let data = source(&vec![(body.clone(), wire.clone())], Duration::ZERO);
        let (node, server) = observer_for(data.clone(), Profile::CaCanary).await?;
        let allowed = HashSet::new();
        db.index_block(&block("root", 0, &[], vec![]), None, &allowed)
            .await?;
        let wrong = db.clone().with_profile(Profile::Uint256);
        ensure!(wrong.index_block(&body, None, &allowed).await.is_err());
        ensure!(!db.has_block("a").await?);
        db.index_block(&body, None, &allowed).await?;
        db.advance_cursor(1).await?;

        // A restart without NODE_PROTOCOL_PROFILE must not acknowledge an
        // empty wallet history just because uint256 can parse the same wire.
        ensure!(wrong.check_stored_profile().await.is_err());
        ensure!(
            wrong
                .repair_block(&body, Some(wire.clone()), &allowed)
                .await
                .is_err()
        );
        let deploys = wrong.replay_deploys("a").await?;
        let reports = wrong.decode_trace(wire, "a", &["d"])?;
        ensure!(wrong.publish_replay("a", &deploys, reports).await.is_err());
        ensure!(db.ready_replays(&[], 1).await? == ["a"]);
        ensure!(replay::status(pool).await?["complete_through"] == 0);
        let settings = Settings::new(1, 65536, 5, 65536)?;
        data.fault.store(5, Ordering::SeqCst);
        replay::attempt(&db, &node, &metrics, "a", settings).await?;
        let state = replay::status(pool).await?;
        ensure!(
            state["complete_through"] == 0
                && state["stopped"] == 1
                && state["unsupported"] == 1
                && state["sample"][0]["state"] == "exhausted"
                && state["sample"][0]["attempts"] == 1,
            "{state}"
        );
        ensure!(db.ready_replays(&[], 1).await?.is_empty());
        let count = async || {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM transfers WHERE block_hash='a'")
                .fetch_one(pool)
                .await
        };
        ensure!(count().await? == 0);
        data.fault.store(0, Ordering::SeqCst);
        replay::requeue(pool, "a").await?;
        replay::attempt(&db, &node, &metrics, "a", settings).await?;
        let state = replay::status(pool).await?;
        ensure!(
            state["complete_through"] == 1 && state["stopped"] == 0 && state["unsupported"] == 0,
            "{state}"
        );
        ensure!(count().await? == 1);
        server.abort();
        Ok(())
    })
    .await
}

fn fixture() -> Corpus {
    let mut root = block("root", 0, &[], vec![]);
    root["blockInfo"]["bonds"] = json!([{"validator":PK,"stake":"123456789012345678901234567890"}]);
    let mut rows = vec![(root, vec![])];
    let mut add = |hash: &str, h, parents: &[&str], id: &str, events| {
        let deploys = if id.is_empty() {
            vec![]
        } else {
            vec![deploy(id)]
        };
        rows.push((block(hash, h, parents, deploys), report(hash, id, events)));
    };
    add("a", 1, &["root"], "same", vec![call()]);
    add("b", 1, &["root"], "same", vec![call()]);
    add(
        "fast",
        1,
        &["root"],
        "instant",
        vec![call(), response(true)],
    );
    add(
        "no",
        1,
        &["root"],
        "rejected",
        vec![call(), response(false)],
    );
    add("open", 1, &["root"], "pending", vec![call()]);
    add("fee", 1, &["root"], "fee", vec![call(), response(true)]);
    add(
        "failed",
        1,
        &["root"],
        "failed",
        vec![call(), response(true)],
    );
    add("empty", 2, &["a"], "", vec![]);
    add("later", 3, &["empty"], "completion", vec![response(true)]);
    add("merge", 4, &["b", "later"], "", vec![]);
    for (body, wire) in &mut rows {
        if body["blockInfo"]["blockHash"] == "fee" || body["blockInfo"]["blockHash"] == "failed" {
            let mut value: Value = serde_json::from_slice(wire).unwrap();
            let d = &mut value["report"]["deploys"][0];
            if body["blockInfo"]["blockHash"] == "fee" {
                d["report"][0]["phase"] = json!("REPORT_PHASE_PRECHARGE");
            } else {
                d["deployInfo"]["errored"] = json!(true);
            }
            *wire = serde_json::to_vec(&value).unwrap();
        }
    }
    rows
}

fn source(rows: &Corpus, delay: Duration) -> Arc<Observer> {
    let reports = rows
        .iter()
        .map(|(b, w)| {
            (
                b["blockInfo"]["blockHash"].as_str().unwrap().to_owned(),
                w.clone(),
            )
        })
        .collect();
    Arc::new(Observer {
        reports,
        delay,
        ..Default::default()
    })
}

async fn ledger(pool: &PgPool) -> Result<Vec<String>> {
    let mut result = vec![];
    for (table, omit) in [
        ("blocks", vec!["created_at"]),
        ("block_parents", vec!["created_at"]),
        ("native_transfer_calls", vec![]),
        ("native_transfer_results", vec![]),
        ("native_transfer_result_aliases", vec![]),
        ("transfers", vec!["id", "created_at"]),
        ("native_transfer_lifecycle", vec!["transfer_id"]),
        ("deployments", vec!["created_at"]),
    ] {
        let sql = format!("SELECT (to_jsonb(t)-$1::text[])::text FROM {table} t ORDER BY 1");
        result.push(table.into());
        result.extend(
            sqlx::query_scalar::<_, String>(&sql)
                .bind(omit)
                .fetch_all(pool)
                .await?,
        );
    }
    Ok(result)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses disposable PostgreSQL databases and a loopback observer"]
async fn replay_survives_faults_and_matches_the_synchronous_ledger() -> Result<()> {
    let rows = fixture();
    let mut expected = vec![];
    with_database(async |pool| {
        crate::migrate::migrator().run(pool).await?;
        let sync = Store::new(pool.clone(), 18, 0, Arc::new(Metrics::default()));
        for (body, wire) in &rows {
            sync.index_block(body, Some(wire.clone()), &HashSet::new())
                .await?;
        }
        expected = ledger(pool).await?;
        Ok(())
    })
    .await?;
    with_database(async |pool| {
        crate::migrate::migrator().run(pool).await?;
        let metrics = Arc::new(Metrics::default());
        let make = || Store::new(pool.clone(), 18, 0, metrics.clone()).with_replay_queue(true);
        let db = make();
        let data = source(&rows, Duration::from_millis(2));
        let (node, server) = observer(data.clone()).await?;
        let node = node.with_metrics(metrics.clone());
        let settings = Settings::new(2, 131072, 2, 1 << 20)?;
        let orphan = block("orphan", 2, &["absent"], vec![]);
        ensure!(
            db.index_block(&orphan, None, &HashSet::new())
                .await
                .unwrap_err()
                .is::<MissingParents>()
        );
        for (body, _) in &rows {
            db.index_block(body, None, &HashSet::new()).await?;
        }
        db.advance_cursor(4).await?;
        ensure!(replay::ensure_drained(pool).await.is_err());
        data.fault.store(1, Ordering::SeqCst);
        replay::attempt(&db, &node, &metrics, "a", settings).await?;
        let status = replay::status(pool).await?;
        ensure!(
            status["retrying"] == 1 && status["blocked"] == 3 && status["complete_through"] == 0,
            "{status}"
        );
        ensure!(!db.ready_replays(&[], 20).await?.contains(&"a".to_owned()));
        // Restart with no in-memory state. Other siblings drain even though a
        // parent is unavailable. The empty child must still fence its response.
        data.fault.store(2, Ordering::SeqCst);
        let task = tokio::spawn(replay::run(make(), node.clone(), metrics.clone(), settings));
        timeout(Duration::from_secs(12), async {
            loop {
                let status = replay::status(pool).await?;
                if status["stopped"] == 1 && status["pending"] == 3 {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        task.abort();
        let _ = task.await;
        let failure: String =
            sqlx::query_scalar("SELECT failure FROM transfer_replay_jobs WHERE block_hash='a'")
                .fetch_one(pool)
                .await?;
        ensure!(failure == "oversized");
        ensure!(db.cursor().await? == Some(4));
        let mut cfg = crate::config::Config::from_env()?;
        cfg.replay = settings;
        let app = crate::api::router(pool.clone(), node.clone(), metrics.clone(), &cfg, None)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let api = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::builder().no_proxy().build()?;
        let public: Value = client
            .get(format!("{url}/status"))
            .send()
            .await?
            .json()
            .await?;
        let progress = &public["transfer_replay"];
        ensure!(progress["worker_response_limit_bytes"] == 65536);
        ensure!(public["indexer"]["last_indexed_block"] == 4 && progress["height"] == 4);
        ensure!(progress["complete_through"] == 0 && progress["stopped"] == 1);
        ensure!(progress["sample"][0]["block_hash"] == "a");
        let scrape = client
            .get(format!("{url}/metrics"))
            .send()
            .await?
            .text()
            .await?;
        ensure!(scrape.contains("indexer_transfer_replay_jobs{state=\"stopped\"} 1"));
        ensure!(scrape.contains("indexer_transfer_replay_lag_blocks 4"));
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT deploy_id FROM transfers WHERE block_number>0")
                .fetch_all(pool)
                .await?;
        ensure!(stored == ["instant"]);
        ensure!(data.peak.load(Ordering::SeqCst) <= 2);
        for (fault, reason) in [(3, "gone"), (4, "invalid")] {
            replay::requeue(pool, "a").await?;
            data.fault.store(fault, Ordering::SeqCst);
            replay::attempt(
                &db,
                &node,
                &metrics,
                "a",
                Settings {
                    attempts: 1,
                    ..settings
                },
            )
            .await?;
            let status = replay::status(pool).await?;
            ensure!(status["sample"][0]["failure"] == reason, "{status}");
        }
        data.fault.store(0, Ordering::SeqCst);
        replay::requeue(pool, "a").await?;
        ensure!(replay::requeue(pool, "a").await.is_err());
        for hash in ["a", "empty", "later", "merge"] {
            let fresh = make();
            ensure!(fresh.ready_replays(&[], 1).await? == [hash]);
            replay::attempt(&fresh, &node, &metrics, hash, settings).await?;
        }
        server.abort();
        replay::ensure_drained(pool).await?;
        ensure!(replay::status(pool).await?["complete_through"] == 4);
        let public: Value = client
            .get(format!("{url}/status"))
            .send()
            .await?
            .json()
            .await?;
        ensure!(public["transfer_replay"]["complete_through"] == 4);
        ensure!(public["transfer_replay"]["pending"] == 0);
        ensure!(public["replay"]["decode_failed"] == false);
        api.abort();
        let actual = ledger(pool).await?;
        ensure!(actual.len() == expected.len(), "ledger row count changed");
        for (row, want) in actual.iter().zip(&expected) {
            ensure!(row == want, "ledger mismatch: {row} vs {want}");
        }
        ensure!(
            !make()
                .index_block(&rows[1].0, None, &HashSet::new())
                .await?
                .inserted
        );
        replay::ensure_drained(pool).await?;
        Ok(())
    })
    .await
}
