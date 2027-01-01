//! Compare the actual block transaction on each side of the trigger upgrade.
use super::*;

async fn snapshot(pool: &PgPool) -> Result<(i64, i64)> {
    // The writer uses one session so its relation statistics can be flushed
    // immediately. Attribute WAL to the deployment statements, including triggers.
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(pool)
        .await?;
    Ok(sqlx::query_as(
        "SELECT pg_stat_get_tuples_updated('blocks'::regclass),
                coalesce(sum(wal_bytes),0)::bigint FROM pg_stat_statements
         WHERE dbid=(SELECT oid FROM pg_database WHERE datname=current_database())
           AND toplevel AND query LIKE 'INSERT INTO deployments(%'",
    )
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
#[ignore = "set INDEXER_COUNT_BENCH=1 with disposable PostgreSQL and pg_stat_statements"]
async fn deployment_count_benchmark() -> Result<()> {
    if std::env::var("INDEXER_COUNT_BENCH").as_deref() != Ok("1") {
        return Ok(());
    }
    for version in [
        migrate::BLOCK_DEPLOYMENT_COUNTS_VERSION,
        migrate::BATCH_DEPLOYMENT_COUNTS_VERSION,
    ] {
        with_database(async |pool| {
            migrate::migrator_through(version).run(pool).await?;
            sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
                .execute(pool)
                .await?;
            let writer = PgPoolOptions::new()
                .max_connections(1)
                .connect_with((*pool.connect_options()).clone())
                .await?;
            let store = Store::new(writer, 18, 0, Arc::default()).with_transfer_extraction(false);
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&store.pool)
                .await?;
            for size in [4, 512, 513] {
                for sample in 0..=5 {
                    let prefix = format!("{size}-{sample}");
                    let rows = (0..size)
                        .map(|i| deploy(&format!("{prefix}-{i}")))
                        .collect::<Vec<_>>();
                    for op in ["insert", "move"] {
                        let body = block(&format!("{prefix}-{op}"), 1, &[], rows.clone());
                        let before = snapshot(&store.pool).await?;
                        let mut polls = 0;
                        let mut waits = 0;
                        let monitor = async {
                            loop {
                                waits += sqlx::query_scalar::<_, i64>(
                                    "SELECT count(*) FROM pg_stat_activity
                                     WHERE pid=$1 AND wait_event_type='Lock'",
                                )
                                .bind(pid)
                                .fetch_one(pool)
                                .await?;
                                polls += 1;
                                tokio::time::sleep(Duration::from_millis(1)).await;
                            }
                        };
                        let allowed = HashSet::new();
                        tokio::select! {
                            result = store.index_block(&body, None, &allowed) => ensure!(result?.inserted),
                            result = monitor => return result,
                        }
                        let after = snapshot(&store.pool).await?;
                        let ms = store.metrics.replay().transaction_seconds.unwrap() * 1000.;
                        let changes = after.0 - before.0;
                        let wal = after.1 - before.1;
                        eprintln!(
                            "COUNTS {version} {size} {sample} {op} {changes} {wal} {ms:.3} {waits}/{polls}"
                        );
                    }
                }
            }
            store.pool.close().await;
            Ok(())
        })
        .await?;
    }
    Ok(())
}
