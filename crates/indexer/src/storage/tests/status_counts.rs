use super::*;
use crate::{api, config::Config, node::NodeClient};
use std::time::Duration;
use tokio::{task::JoinSet, time::timeout};

const READERS: u32 = 8;

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn simultaneous_status_readers_share_counts_after_commit() -> Result<()> {
    with_database(run).await
}

async fn run(pool: &PgPool) -> Result<()> {
    crate::migrate::migrator().run(pool).await?;
    let db = PgPoolOptions::new()
        .max_connections(READERS)
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    for (enabled, height) in [(true, 1), (false, 2)] {
        let metrics = Arc::new(Metrics::default());
        let store = Store::new(pool.clone(), 18, 0, metrics.clone());
        let cfg = Config::from_env()?;
        let app = if enabled {
            let node = NodeClient::new("127.0.0.1", 1, 1, "classic", Duration::from_secs(2), 1024)?;
            api::router(db.clone(), node, metrics.clone(), &cfg, None)?
        } else {
            api::uncached_reads(db.clone(), metrics.clone(), cfg)?
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/status", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let status = async || -> Result<Value> {
            Ok(client
                .get(&url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?)
        };
        ensure!(status().await?["database"]["total_blocks"] == height - 1);
        let id = format!("d{height}");
        let hash = format!("b{height}");
        let wire = report(&hash, &id, vec![call(), response(true)]);
        store
            .index_block(
                &block(&hash, height, &[], vec![deploy(&id)]),
                Some(wire),
                &HashSet::new(),
            )
            .await?;
        store.advance_cursor(height).await?;
        metrics.invalidate();

        // Only the count SQL touches transfers. Block it until the whole
        // burst has arrived and count the waiting statements in pg_locks.
        // No extensions or timing assumptions about query duration needed.
        let mut gate = pool.begin().await?;
        sqlx::query("LOCK TABLE transfers IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *gate)
            .await?;
        let misses = metrics.cache_misses.with_label_values(&["status"]);
        let before = misses.get();
        let mut readers = JoinSet::new();
        for _ in 0..READERS {
            let request = client.get(&url);
            readers.spawn(async move {
                request
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await
            });
        }
        let waiting = timeout(Duration::from_secs(10), async {
            loop {
                let blocked: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_locks WHERE NOT granted AND mode='AccessShareLock'
                     AND database=(SELECT oid FROM pg_database WHERE datname=current_database())
                     AND relation='transfers'::regclass",
                )
                .fetch_one(pool)
                .await?;
                if (enabled && misses.get() - before == u64::from(READERS) && blocked > 0)
                    || (!enabled && blocked == i64::from(READERS))
                {
                    return Ok::<_, sqlx::Error>(blocked);
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        gate.commit().await?;
        ensure!(waiting == if enabled { 1 } else { i64::from(READERS) });
        while let Some(reader) = readers.join_next().await {
            let data = reader??;
            for key in ["total_blocks", "total_deployments", "total_transfers"] {
                ensure!(data["database"][key] == height);
            }
            ensure!(data["indexer"]["last_indexed_block"] == height);
        }
        // Cursor and replay state stay live even on a warm counts hit.
        store.advance_cursor(height + 1).await?;
        let current = status().await?;
        ensure!(current["transfer_replay"]["height"] == height + 1);
        ensure!(current["indexer"]["last_indexed_block"] == height + 1);
        ensure!(current["database"]["total_blocks"] == height);
        if enabled {
            ensure!(metrics.cache_hits.with_label_values(&["status"]).get() == 1);
        }
        server.abort();
    }
    db.close().await;
    Ok(())
}
