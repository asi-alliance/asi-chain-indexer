use super::*;
use crate::replay::PublishOutcome::Published;

async fn counts(db: &mut PgConnection) -> Result<Vec<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT transfers_count FROM network_metrics_buckets ORDER BY bucket_start",
    )
    .fetch_all(db)
    .await?)
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn sparse_bucket_recount_matches_integer_bounds_and_serializes_refresh() -> Result<()> {
    with_database(async |pool| {
        crate::migrate::migrator().run(pool).await?;
        let store = Store::new(pool.clone(), 18, 0, Arc::default());
        let source = block("a", 1, &[], vec![deploy("d")]);
        store
            .index_block(
                &source,
                Some(report("a", "d", vec![call(), response(true)])),
                &HashSet::new(),
            )
            .await?;
        // Off-grid, overlapping, adjacent, empty, reversed and sub-ms buckets.
        // Sentinels make even a zero-count update of an unrelated row visible.
        sqlx::raw_sql(
            "INSERT INTO network_metrics_buckets (bucket_start, bucket_end, transfers_count)
             SELECT 'epoch'::timestamptz + lo * interval '1 microsecond',
                    'epoch'::timestamptz + hi * interval '1 microsecond', -1
             FROM (VALUES (-5000, -1), (-1, 1000000), (1000000, 1001000),
                          (1001500, 1002999), (1001999, 1003000), (1003000, 1004000),
                          (1005000, 1005000), (1007000, 1006000), (1010000, 1019000),
                          (50000000, 50110000)) b(lo, hi)",
        )
        .execute(pool)
        .await?;
        let mut points = vec![json!({"ts":1001}); 500];
        for ts in [i64::MIN, -1, 1004, 1006, 50000, i64::MAX] {
            points.push(json!({"ts":ts}));
        }
        points.push(json!({"ts":null}));
        let mut tx = pool.begin().await?;
        intents::reconcile_buckets(&mut tx, &points).await?;
        ensure!(counts(&mut tx).await? == [-1, 0, -1, 1, 1, -1, -1, -1, -1, 0]);

        // A second session must skip its refresh until the recount commits.
        let mut other = pool.acquire().await?;
        ensure!(
            !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock(14852,705)")
                .fetch_one(&mut *other)
                .await?
        );
        sqlx::query("SELECT refresh_network_metrics_buckets(1,300)")
            .execute(&mut *other)
            .await?;
        ensure!(counts(&mut other).await? == [-1; 10]);
        tx.rollback().await?;
        ensure!(counts(&mut other).await? == [-1; 10]);
        sqlx::query("SELECT refresh_network_metrics_buckets(1,300)")
            .execute(&mut *other)
            .await?;
        ensure!(counts(&mut other).await? != [-1; 10]);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn replay_moves_a_transfer_between_old_and_new_buckets_atomically() -> Result<()> {
    with_database(async |pool| {
        crate::migrate::migrator().run(pool).await?;
        let db = Store::new(pool.clone(), 18, 0, Arc::default()).with_replay_queue(true);
        sqlx::query(
            "INSERT INTO network_metrics_buckets (bucket_start, bucket_end)
             SELECT to_timestamp(s), to_timestamp(s+300) FROM (VALUES (0),(300),(40000)) t(s)",
        )
        .execute(pool)
        .await?;
        let mut observer = pool.acquire().await?;
        let publish = async |hash: &str| {
            let deploys = db.replay_deploys(hash).await?;
            let wire = report(hash, "same", vec![call(), response(true)]);
            let events = db.decode_trace(wire, hash, &["same"])?;
            db.publish_replay(hash, &deploys, events).await
        };
        let mut old = block("old", 1, &[], vec![deploy("same")]);
        old["blockInfo"]["timestamp"] = json!(40_000_000);
        db.index_block(&old, None, &HashSet::new()).await?;
        publish("old").await?;
        ensure!(counts(&mut observer).await? == [0, 0, 1]);

        let late = block("late", 1, &[], vec![deploy("same")]);
        db.index_block(&late, None, &HashSet::new()).await?;
        ensure!(counts(&mut observer).await? == [0, 0, 0]);
        sqlx::raw_sql(
            "CREATE FUNCTION fail_ack() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'interrupted'; END $$;
             CREATE TRIGGER interrupt BEFORE DELETE ON transfer_replay_jobs
             FOR EACH ROW EXECUTE FUNCTION fail_ack()",
        )
        .execute(pool)
        .await?;
        ensure!(publish("late").await.is_err());
        ensure!(counts(&mut observer).await? == [0, 0, 0]);
        sqlx::query("DROP TRIGGER interrupt ON transfer_replay_jobs")
            .execute(pool)
            .await?;
        ensure!(publish("late").await? == Published(1));
        ensure!(counts(&mut observer).await? == [1, 0, 0]);
        Ok(())
    })
    .await
}
