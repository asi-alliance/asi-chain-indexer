use super::*;
use crate::{
    config::Config,
    metrics::Metrics,
    node::NodeClient,
    storage::{Store, tests::with_database},
    sync::Sync,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

#[derive(Clone)]
struct Observer {
    profile: Profile,
    mixed: bool,
    header_only: bool,
    bytes: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
    head_reads: Arc<AtomicUsize>,
}

fn id(n: i64) -> String {
    format!("{n:064x}")
}

impl Observer {
    fn message(&self, name: &str) -> DynamicMessage {
        DynamicMessage::new(self.profile.pool().get_message_by_name(name).unwrap())
    }

    fn amount(&self) -> Value {
        match self.profile {
            Profile::Classic => Value::I64(123),
            Profile::Uint256 => Value::String("123".into()),
        }
    }

    fn light(&self, n: i64, summary: bool) -> DynamicMessage {
        // Two served siblings, one late ancestor, an empty merge and a
        // nonempty finalized head. The sparse summaries require full reads.
        let height = if n > 50 { 1 } else { n };
        let parents = if self.mixed && n == 2 {
            vec![51, 1, 52]
        } else {
            vec![height - 1]
        };
        let mut bond = self.message("casper.BondInfo");
        bond.set_field_by_name("validator", Value::String("validator".into()));
        bond.set_field_by_name("stake", self.amount());
        let mut justification = self.message("casper.JustificationInfo");
        justification.set_field_by_name("validator", Value::String("validator".into()));
        justification.set_field_by_name("latestBlockHash", Value::String(id(parents[0])));
        let mut info = self.message("casper.LightBlockInfo");
        for (field, value) in [
            ("blockHash", Value::String(id(n))),
            ("blockNumber", Value::I64(height)),
            ("timestamp", Value::I64(1000 + height)),
            ("version", Value::I64(1)),
            ("seqNum", Value::I64(n)),
            ("sender", Value::String("validator".into())),
            ("shardId", Value::String("test".into())),
            ("sig", Value::String(id(n))),
            ("sigAlgorithm", Value::String("secp256k1".into())),
            ("preStateHash", Value::String(id(n - 1))),
            ("postStateHash", Value::String(id(n))),
            (
                "parentsHashList",
                Value::List(parents.into_iter().map(|p| Value::String(id(p))).collect()),
            ),
            ("bonds", Value::List(vec![Value::Message(bond)])),
            (
                "justifications",
                Value::List(vec![Value::Message(justification)]),
            ),
            ("isFinalized", Value::Bool(n != 51)),
            (
                "faultTolerance",
                Value::F32(if n == 51 { -1.0 } else { 0.75 }),
            ),
        ] {
            info.set_field_by_name(field, value);
        }
        if !(self.mixed && summary && (n == 51 || n == 1 && !self.header_only)) {
            info.set_field_by_name("blockSize", Value::String("700".into()));
        }
        if self.mixed && (n == 3 || n == 1 && !summary) {
            info.set_field_by_name("deployCount", Value::I32(1));
        }
        info
    }

    fn count(&self, message: DynamicMessage) -> DynamicMessage {
        self.bytes
            .fetch_add(message.encoded_len(), Ordering::Relaxed);
        message
    }
}

impl UnaryService<DynamicMessage> for Observer {
    type Response = DynamicMessage;
    type Future = future::Ready<Result<Response<Self::Response>, Status>>;

    fn call(&mut self, req: Request<DynamicMessage>) -> Self::Future {
        let query = req.into_inner();
        let hash = query.get_field_by_name("hash");
        let n = if let Some(hash) = &hash {
            self.reads.fetch_add(1, Ordering::Relaxed);
            i64::from_str_radix(hash.as_str().unwrap(), 16).unwrap()
        } else if self.mixed {
            3
        } else {
            50
        };
        if self.mixed && n == 3 && hash.is_some() {
            self.head_reads.fetch_add(1, Ordering::Relaxed);
        }
        let mut block = self.message("casper.BlockInfo");
        block.set_field_by_name("blockInfo", Value::Message(self.light(n, false)));
        if self.mixed && matches!(n, 1 | 3) && (hash.is_some() || !self.header_only) {
            let mut d = self.message("casper.DeployInfo");
            d.set_field_by_name("deployer", Value::String("sender".into()));
            d.set_field_by_name("sig", Value::String(format!("d{n}")));
            d.set_field_by_name("phloPrice", self.amount());
            d.set_field_by_name("term", Value::String("Nil".into()));
            block.set_field_by_name("deploys", Value::List(vec![Value::Message(d)]));
        }
        let mut reply = self.message(if hash.is_some() {
            "casper.v1.BlockResponse"
        } else {
            "casper.v1.LastFinalizedBlockResponse"
        });
        reply.set_field_by_name("blockInfo", Value::Message(block));
        future::ready(Ok(Response::new(self.count(reply))))
    }
}

impl ServerStreamingService<DynamicMessage> for Observer {
    type Response = DynamicMessage;
    type ResponseStream = stream::BoxStream<'static, Result<DynamicMessage, Status>>;
    type Future = future::Ready<Result<Response<Self::ResponseStream>, Status>>;

    fn call(&mut self, req: Request<DynamicMessage>) -> Self::Future {
        let query = req.into_inner();
        let start = query
            .get_field_by_name("startBlockNumber")
            .unwrap()
            .as_i64()
            .unwrap();
        let ids = if self.mixed {
            match start {
                1 => vec![3, 51, 2, 1],
                3 => vec![3],
                _ => vec![2, 3],
            }
        } else {
            (1..=50).collect()
        };
        let observer = self.clone();
        let replies = stream::iter(ids)
            .map(move |n| {
                let mut reply = observer.message("casper.v1.BlockInfoResponse");
                reply.set_field_by_name("blockInfo", Value::Message(observer.light(n, true)));
                Ok(observer.count(reply))
            })
            .boxed();
        future::ready(Ok(Response::new(replies)))
    }
}

fn router(observer: &Observer) -> Router {
    let mut app = Router::new();
    for (name, query) in [
        ("getBlock", "casper.BlockQuery"),
        ("lastFinalizedBlock", "casper.LastFinalizedBlockQuery"),
        ("getBlocksByHeights", "casper.BlocksQueryByHeight"),
    ] {
        let service = observer.clone();
        app = app.route(
            &format!("/casper.v1.DeployService/{name}"),
            post(move |req| {
                let service = service.clone();
                async move {
                    let codec =
                        NodeCodec(service.profile.pool().get_message_by_name(query).unwrap());
                    let mut grpc = tonic::server::Grpc::new(codec);
                    if name == "getBlocksByHeights" {
                        grpc.server_streaming(service, req).await
                    } else {
                        grpc.unary(service, req).await
                    }
                }
            }),
        );
    }
    app
}

async fn run(profile: &str, mixed: bool, reuse: bool) -> Result<Vec<serde_json::Value>> {
    let mut rows = vec![];
    with_database(async |pool| {
        rows = trial(pool, profile, mixed, reuse).await?;
        Ok(())
    })
    .await?;
    Ok(rows)
}

async fn trial(
    pool: &sqlx::PgPool,
    profile: &str,
    mixed: bool,
    reuse: bool,
) -> Result<Vec<serde_json::Value>> {
    let mut rows = vec![];
    crate::migrate::migrator().run(pool).await?;
    let observer = Observer {
        profile: Profile::parse(profile)?,
        mixed,
        header_only: !reuse,
        reads: Arc::default(),
        bytes: Arc::default(),
        head_reads: Arc::default(),
    };
    let (port, server) = serve(router(&observer)).await;
    let metrics = Arc::new(Metrics::default());
    let node = NodeClient::new(
        "127.0.0.1",
        port,
        port,
        profile,
        Duration::from_secs(5),
        1024 * 1024,
    )?
    .with_metrics(metrics.clone());
    let mut cfg = Config {
        start: 1,
        batch: 50,
        delay: Duration::ZERO,
        recovery_steps: 1,
        transfers: true,
        trust_empty_summaries: reuse,
        ..Config::from_env()?
    };
    let store = Store::new(pool.clone(), 18, 1, metrics.clone()).with_replay_queue(true);
    let mut writer = Sync::new(store.clone(), node.clone(), metrics.clone(), cfg.clone()).await?;
    let started = Instant::now();
    writer.cycle().await?;
    if mixed {
        ensure!(store.cursor().await? == Some(1));
        ensure!(store.state("ancestor_recovery_path").await?.is_some());
        cfg.recovery_steps = 64;
        writer = Sync::new(store.clone(), node, metrics, cfg).await?;
        writer.cycle().await?;
    }
    ensure!(store.cursor().await? == Some(if mixed { 3 } else { 50 }));
    let elapsed = started.elapsed();
    let reads = observer.reads.load(Ordering::Relaxed);
    if mixed {
        ensure!((observer.head_reads.load(Ordering::Relaxed) == 0) == reuse);
    } else {
        ensure!(reads == if reuse { 0 } else { 50 });
        let peak = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        eprintln!(
            "{profile} reuse={reuse} reads={reads} protobuf_bytes={} elapsed={elapsed:?} {:?}",
            observer.bytes.load(Ordering::Relaxed),
            peak.lines().find(|line| line.starts_with("VmHWM:"))
        );
    }
    writer.cycle().await?;
    ensure!(observer.reads.load(Ordering::Relaxed) == reads);
    ensure!(writer.observed_tip().unwrap().get("deploys").is_none());
    for table in [
        "blocks",
        "deployments",
        "block_parents",
        "validator_bonds",
        "validators",
        "block_validators",
        "transfer_replay_jobs",
        "indexer_state",
    ] {
        let records: Vec<serde_json::Value> = sqlx::query_scalar(&format!(
                "SELECT to_jsonb(t) - ARRAY['created_at','updated_at','queued_at','next_attempt'] FROM {table} t ORDER BY 1"
            )).fetch_all(pool).await?;
        if table == "deployments" && mixed {
            ensure!(records.len() == 2);
        }
        rows.extend(records);
    }
    server.abort();
    Ok(rows)
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn reused_finalized_deploys_wait_before_synchronous_trace() -> Result<()> {
    with_database(async |pool| {
        crate::migrate::migrator().run(pool).await?;
        let observer = Observer {
            profile: Profile::Classic,
            mixed: true,
            header_only: false,
            reads: Arc::default(),
            bytes: Arc::default(),
            head_reads: Arc::default(),
        };
        let (grpc, server) = serve(router(&observer)).await;
        let arrival = Arc::new(std::sync::OnceLock::new());
        let trace = arrival.clone();
        let app = Router::new().route(
            "/reporting/trace",
            axum::routing::get(move || {
                trace.set(Instant::now()).unwrap();
                async {
                    axum::Json(serde_json::json!({"type":"block-traces-report","report":{
                        "blockInfo":{"blockHash":id(3)},
                        "deploys":[{"deployInfo":{"sig":"d3"},
                        "report":[{"phase":"REPORT_PHASE_USER","events":[]}]}]
                    }}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let http = listener.local_addr()?.port();
        let api = tokio::spawn(async move { axum::serve(listener, app).await });
        let node = NodeClient::new(
            "127.0.0.1",
            grpc,
            http,
            "classic",
            Duration::from_secs(5),
            1024 * 1024,
        )?;
        let delay = Duration::from_millis(300);
        let cfg = Config {
            start: 3,
            delay,
            transfers: true,
            trust_empty_summaries: false,
            ..Config::from_env()?
        };
        let metrics = Arc::new(Metrics::default());
        let store = Store::new(pool.clone(), 18, 3, metrics.clone());
        let mut writer = Sync::new(store.clone(), node, metrics, cfg).await?;
        let start = Instant::now();
        writer.cycle().await?;
        api.abort();
        server.abort();
        ensure!(observer.head_reads.load(Ordering::Relaxed) == 0);
        let waited = arrival
            .get()
            .context("missing trace request")?
            .duration_since(start);
        ensure!(waited >= delay, "trace arrived after only {waited:?}");
        ensure!(store.cursor().await? == Some(3));
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn reuse_matches_full_reads_in_both_profiles() -> Result<()> {
    for profile in ["classic", "uint256"] {
        for mixed in [false, true] {
            let full = run(profile, mixed, false).await?;
            let reused = run(profile, mixed, true).await?;
            ensure!(
                full == reused,
                "stored rows differ for {profile} mixed={mixed}"
            );
        }
    }
    Ok(())
}
