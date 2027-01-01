use super::*;
use crate::{
    alerts::Alerts,
    config::Config,
    metrics::Metrics,
    node::NodeClient,
    replay,
    storage::{Store, tests::with_database},
    sync::Sync,
    sync_loop,
    tasks::Tasks,
};
use axum::{Json, extract::Query, routing::get};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicUsize, Ordering::Relaxed},
    },
    time::Instant,
};
use tokio::{
    sync::{Notify, mpsc},
    time::timeout,
};

const IDLE: Duration = Duration::from_secs(5);
const SHORT: Duration = Duration::from_millis(100);

#[derive(Default)]
struct Counts {
    tip: AtomicI64,
    heads: AtomicUsize,
    ranges: AtomicUsize,
    details: AtomicUsize,
    active: AtomicUsize,
    peak: AtomicUsize,
    validators: AtomicUsize,
    traces: AtomicUsize,
}

#[derive(Clone)]
struct Observer {
    counts: Arc<Counts>,
    faults: bool,
    sibling_first: bool,
}

fn message(name: &str) -> DynamicMessage {
    DynamicMessage::new(Profile::Classic.pool().get_message_by_name(name).unwrap())
}

fn light(hash: &str, h: i64) -> DynamicMessage {
    let mut info = message("casper.LightBlockInfo");
    info.set_field_by_name("blockHash", Value::String(hash.into()));
    info.set_field_by_name("blockNumber", Value::I64(h));
    info.set_field_by_name("blockSize", Value::String("500".into()));
    if h % 10 == 0 {
        info.set_field_by_name("deployCount", Value::I32(1));
    }
    info
}

impl UnaryService<DynamicMessage> for Observer {
    type Response = DynamicMessage;
    type Future = future::Ready<Result<Response<Self::Response>, Status>>;

    fn call(&mut self, req: Request<DynamicMessage>) -> Self::Future {
        let query = req.into_inner();
        let requested = query.get_field_by_name("hash");
        let mut reply = message(if requested.is_some() {
            "casper.v1.BlockResponse"
        } else {
            "casper.v1.LastFinalizedBlockResponse"
        });
        let (hash, h) = if let Some(value) = requested {
            self.counts.details.fetch_add(1, Relaxed);
            let hash = value.as_str().unwrap();
            let h = match hash {
                "ancestor" => 49,
                "ff" => 51,
                _ => hash[1..].parse().unwrap(),
            };
            (hash.to_owned(), h)
        } else {
            self.counts.heads.fetch_add(1, Relaxed);
            let h = self.counts.tip.load(Relaxed);
            (format!("h{h}"), h)
        };
        let mut block = message("casper.BlockInfo");
        let mut info = light(&hash, h);
        if self.faults && h == 50 {
            info.set_field_by_name(
                "parentsHashList",
                Value::List(vec![Value::String("ancestor".into())]),
            );
        }
        block.set_field_by_name("blockInfo", Value::Message(info));
        if h % 10 == 0 {
            let mut deploy = message("casper.DeployInfo");
            deploy.set_field_by_name("sig", Value::String(hash));
            deploy.set_field_by_name("deployer", Value::String("sender".into()));
            block.set_field_by_name("deploys", Value::List(vec![Value::Message(deploy)]));
        }
        reply.set_field_by_name("blockInfo", Value::Message(block));
        future::ready(Ok(Response::new(reply)))
    }
}

impl ServerStreamingService<DynamicMessage> for Observer {
    type Response = DynamicMessage;
    type ResponseStream = stream::BoxStream<'static, Result<DynamicMessage, Status>>;
    type Future = future::Ready<Result<Response<Self::ResponseStream>, Status>>;

    fn call(&mut self, req: Request<DynamicMessage>) -> Self::Future {
        let query = req.into_inner();
        let Some(start) = query.get_field_by_name("startBlockNumber") else {
            // showMainChain maintenance request.
            return future::ready(Ok(Response::new(stream::empty().boxed())));
        };
        let index = self.counts.ranges.fetch_add(1, Relaxed);
        if self.faults && index == 0 {
            return future::ready(Err(Status::unavailable("retry")));
        }
        let start = start.as_i64().unwrap();
        let end = query
            .get_field_by_name("endBlockNumber")
            .unwrap()
            .as_i64()
            .unwrap();
        let mut replies = vec![];
        for h in start..=end {
            if self.faults && index == 1 && h == end {
                break;
            }
            if self.sibling_first && h == 100 {
                let mut sibling = message("casper.v1.BlockInfoResponse");
                sibling.set_field_by_name("blockInfo", Value::Message(light("s100", h)));
                replies.push(Ok(sibling));
                // Omit h100 on the first attempt and once more after restart.
                if index <= 2 {
                    continue;
                }
            }
            let mut reply = message("casper.v1.BlockInfoResponse");
            reply.set_field_by_name("blockInfo", Value::Message(light(&format!("h{h}"), h)));
            replies.push(Ok(reply));
            if self.faults && h == 51 {
                let mut sibling = message("casper.v1.BlockInfoResponse");
                if index == 3 {
                    let mut absent = message("casper.v1.BlockUnavailableInfo");
                    absent.set_field_by_name("hash", Value::Bytes(vec![0xff].into()));
                    absent.set_field_by_name("block_height", Value::I64(h));
                    sibling.set_field_by_name("unavailable", Value::Message(absent));
                } else {
                    sibling.set_field_by_name("blockInfo", Value::Message(light("ff", h)));
                }
                replies.push(Ok(sibling));
            }
        }
        future::ready(Ok(Response::new(stream::iter(replies).boxed())))
    }
}

fn grpc(observer: Observer) -> Router {
    let mut app = Router::new();
    for (name, query) in [
        ("getBlock", "casper.BlockQuery"),
        ("lastFinalizedBlock", "casper.LastFinalizedBlockQuery"),
        ("getBlocksByHeights", "casper.BlocksQueryByHeight"),
        ("showMainChain", "casper.BlocksQuery"),
    ] {
        let service = observer.clone();
        app = app.route(
            &format!("/casper.v1.DeployService/{name}"),
            post(move |req| {
                let service = service.clone();
                async move {
                    let codec =
                        NodeCodec(Profile::Classic.pool().get_message_by_name(query).unwrap());
                    let mut grpc = tonic::server::Grpc::new(codec);
                    let counts = service.counts.clone();
                    counts
                        .peak
                        .fetch_max(counts.active.fetch_add(1, Relaxed) + 1, Relaxed);
                    tokio::task::yield_now().await;
                    let result = if matches!(name, "getBlocksByHeights" | "showMainChain") {
                        grpc.server_streaming(service, req).await
                    } else {
                        grpc.unary(service, req).await
                    };
                    counts.active.fetch_sub(1, Relaxed);
                    result
                }
            }),
        );
    }
    app
}

fn http(counts: Arc<Counts>) -> Router {
    let traces = counts.clone();
    Router::new().route("/api/validators", get(move || {
        counts.validators.fetch_add(1,Relaxed);
        async { Json(json!({"validators":[]})) }
    })).route("/api/epoch",get(||async { Json(json!({})) }))
      .route("/reporting/trace",get(move |Query(q): Query<HashMap<String,String>>| {
          traces.traces.fetch_add(1,Relaxed);
          async move {
              let hash = &q["blockHash"];
              Json(json!({"type":"block-traces-report","report":{"blockInfo":{"blockHash":hash},
                  "deploys":[{"deployInfo":{"sig":hash},"report":[{"phase":"REPORT_PHASE_USER","events":[]}]}]}}))
          }
      }))
}

async fn trial(pool: &sqlx::PgPool, pages: usize, queued: bool, faults: bool) -> Result<()> {
    crate::migrate::migrator().run(pool).await?;
    let counts = Arc::new(Counts::default());
    counts.tip.store(1000, Relaxed);
    let (port, server) = serve(grpc(Observer {
        counts: counts.clone(),
        faults,
        sibling_first: false,
    }))
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let http_port = listener.local_addr()?.port();
    let app = http(counts.clone());
    let api = tokio::spawn(async move { axum::serve(listener, app).await });
    let metrics = Arc::new(Metrics::default());
    let node = NodeClient::new("127.0.0.1", port, http_port, "classic", IDLE, 1024 * 1024)?
        .with_metrics(metrics.clone());
    let cfg = Config {
        start: 1,
        interval: IDLE,
        batch: 50,
        prefetch: 2,
        delay: Duration::ZERO,
        recovery_steps: 1,
        transfers: true,
        replay: replay::Settings::new(usize::from(queued), 1024 * 1024, 5, 1024 * 1024)?,
        ..Config::from_env()?
    };
    let db = Store::new(pool.clone(), 18, 1, metrics.clone()).with_replay_queue(queued);
    let writer = Sync::new(db.clone(), node.clone(), metrics.clone(), cfg.clone()).await?;
    let worker = queued.then(|| {
        tokio::spawn(replay::run(
            db.clone(),
            node.clone(),
            metrics.clone(),
            cfg.replay,
        ))
    });
    let services = Tasks {
        cfg,
        db: db.clone(),
        metrics: metrics.clone(),
        node,
        alerts: Alerts::disabled(),
    };
    // Advance only the polling clock. PostgreSQL, gRPC, maintenance and
    // worker transactions run on real time and retain their deadlines.
    let (send, mut waits) = mpsc::channel(1);
    let wake = Arc::new(Notify::new());
    let gate = wake.clone();
    let clock = Arc::new(AtomicUsize::new(0));
    let ticks = clock.clone();
    let base = Instant::now();
    let task = tokio::spawn(sync_loop(
        writer,
        services,
        pages,
        move || base + Duration::from_millis(ticks.load(Relaxed) as u64),
        move |delay| {
            let send = send.clone();
            let gate = gate.clone();
            async move {
                send.send(delay).await.unwrap();
                gate.notified().await;
            }
        },
    ));
    let mut max_lag = 0;
    let mut full = 0;
    let mut short = 0;
    let cycles = if faults { 6 } else { 23 };
    for cycle in 1..=cycles {
        let delay = timeout(Duration::from_secs(30), waits.recv())
            .await?
            .context("sync task stopped")?;
        let height = db.cursor().await?.unwrap_or(-1);
        if faults {
            ensure!(
                height == [-1, 49, 49, 49, 50, 100][cycle - 1],
                "cycle {cycle} cursor {height}"
            );
            ensure!(delay == if cycle == 6 { SHORT } else { IDLE });
            if cycle == 5 {
                ensure!(db.has_block("h51").await? && !db.has_block("ff").await?);
            }
            if cycle == 6 {
                ensure!(db.has_block("ff").await? && db.has_block("ancestor").await?);
            }
        } else {
            let expected = match cycle {
                21 | 22 => 1023,
                23 => 1073,
                _ => 50 * cycle as i64,
            };
            ensure!(height == expected, "cycle {cycle} cursor {height}");
            let lag = replay::status(pool).await?["lag_blocks"].as_i64().unwrap();
            max_lag = max_lag.max(lag);
            if queued {
                timeout(IDLE, async {
                    while replay::ensure_drained(pool).await.is_err() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await?;
            }
            if cycle < 20 {
                ensure!(
                    delay == if cycle % pages == 0 { IDLE } else { SHORT },
                    "delay at page {cycle}: {delay:?}"
                );
                full += usize::from(delay == IDLE);
                short += usize::from(delay == SHORT);
            }
            if (20..=22).contains(&cycle) {
                ensure!(delay == IDLE);
            }
            if cycle == 20 {
                ensure!(counts.ranges.load(Relaxed) == 20 && counts.heads.load(Relaxed) == 20);
                ensure!(counts.details.load(Relaxed) == 1000 && counts.traces.load(Relaxed) == 100);
                ensure!(counts.validators.load(Relaxed) == 20 / pages);
                ensure!(counts.peak.load(Relaxed) <= 3);
                ensure!(replay::status(pool).await?["lag_blocks"] == 0);
                eprintln!(
                    "pages={pages} queued={queued} idle={full} quick={short} waits_ms={} peak_grpc={} max_transfer_lag={max_lag}",
                    clock.load(Relaxed),
                    counts.peak.load(Relaxed)
                );
                for line in metrics.encode()?.lines().filter(|l| {
                    l.starts_with("indexer_sync_duration_seconds_sum ")
                        || l.starts_with(
                            "indexer_block_stage_duration_seconds_sum{stage=\"transaction\"}",
                        )
                }) {
                    eprintln!("{line}");
                }
                counts.tip.store(1023, Relaxed);
            } else if cycle == 22 {
                ensure!(counts.ranges.load(Relaxed) == 21 && counts.heads.load(Relaxed) == 22);
                counts.tip.store(2000, Relaxed);
            }
        }
        if cycle != cycles {
            clock.fetch_add(delay.as_millis() as usize, Relaxed);
            wake.notify_one();
        }
    }
    // The supervisor cancels a sync task even during a backlog.
    task.abort();
    ensure!(task.await.unwrap_err().is_cancelled());
    if let Some(worker) = worker {
        worker.abort();
        let _ = worker.await;
    }
    api.abort();
    server.abort();
    Ok(())
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn finalized_sibling_cannot_be_skipped_after_restart_and_a_new_tip() -> Result<()> {
    with_database(async |pool| {
        crate::migrate::migrator().run(pool).await?;
        let counts = Arc::new(Counts::default());
        counts.tip.store(100, Relaxed);
        let (port, server) = serve(grpc(Observer {
            counts: counts.clone(),
            faults: false,
            sibling_first: true,
        }))
        .await;
        let node = NodeClient::new("127.0.0.1", port, port, "classic", IDLE, 1024 * 1024)?;
        let metrics = Arc::new(Metrics::default());
        let cfg = Config {
            start: 97,
            batch: 2,
            delay: Duration::ZERO,
            transfers: true,
            ..Config::from_env()?
        };
        let db = Store::new(pool.clone(), 18, cfg.start, metrics.clone()).with_replay_queue(true);
        let mut writer = Sync::new(db.clone(), node.clone(), metrics.clone(), cfg.clone()).await?;
        writer.cycle().await?;
        ensure!(db.cursor().await? == Some(98));
        ensure!(db.state("pending_finalized_block").await?.is_none());

        let error = writer.cycle().await.unwrap_err();
        ensure!(error.to_string().contains("omitted the finalized block"));
        ensure!(db.cursor().await? == Some(99));
        ensure!(db.has_block("s100").await? && !db.has_block("h100").await?);
        ensure!(db.state("pending_finalized_block").await?.is_some());

        counts.tip.store(101, Relaxed);
        writer = Sync::new(db.clone(), node, metrics, cfg).await?;
        let error = writer.cycle().await.unwrap_err();
        ensure!(error.to_string().contains("omitted the finalized block"));
        ensure!(db.cursor().await? == Some(99) && !db.has_block("h101").await?);

        writer.cycle().await?;
        ensure!(db.cursor().await? == Some(100));
        ensure!(db.state("pending_finalized_block").await?.is_none());
        for id in ["h100", "s100"] {
            ensure!(db.has_block(id).await?);
            ensure!(db.replay_deploys(id).await?[0]["sig"] == id);
        }
        writer.cycle().await?;
        ensure!(db.cursor().await? == Some(101));
        ensure!(db.state("pending_finalized_block").await?.is_none());
        server.abort();
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn replay_pressure_disables_acceleration() -> Result<()> {
    with_database(async |pool| {
        let db = Store::new(pool.clone(), 18, 1, Arc::default()).with_replay_queue(true);
        // A missing table must not be interpreted as a drained queue.
        ensure!(!crate::replay_has_capacity(&db, 2, 2).await);
        crate::migrate::migrator().run(pool).await?;
        ensure!(crate::replay_has_capacity(&db, 2, 2).await);
        for id in ["a", "b", "c"] {
            let body = json!({"blockInfo":{"blockNumber":2, "blockHash":id},"deploys":[]});
            db.index_block(&body, None, &Default::default()).await?;
            ensure!(crate::replay_has_capacity(&db, 2, 2).await == (id != "c"));
        }
        sqlx::query("DELETE FROM transfer_replay_jobs WHERE block_hash='c'")
            .execute(pool)
            .await?;
        ensure!(!crate::replay_has_capacity(&db, 4, 2).await);
        sqlx::query("UPDATE transfer_replay_jobs SET attempts=1")
            .execute(pool)
            .await?;
        ensure!(!crate::replay_has_capacity(&db, 2, 2).await);
        sqlx::query("UPDATE transfer_replay_jobs SET attempts=0, state='gone'")
            .execute(pool)
            .await?;
        ensure!(!crate::replay_has_capacity(&db, 2, 2).await);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn retries_recovery_and_unavailable_sibling_wait_for_poll() -> Result<()> {
    with_database(async |pool| trial(pool, 4, false, true).await).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release measurement with a local PostgreSQL role and loopback observer"]
async fn fixed_then_advancing_backlog_with_both_replay_modes() -> Result<()> {
    for queued in [false, true] {
        for pages in [1, 4] {
            with_database(async |pool| trial(pool, pages, queued, false).await).await?;
        }
    }
    Ok(())
}
