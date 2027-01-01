use super::*;
use crate::migrate;
use std::time::Duration;

async fn ledger(db: &mut PgConnection) -> Result<Vec<String>> {
    let mut rows = vec![];
    for table in [
        "native_transfer_calls",
        "native_transfer_results",
        "native_transfer_result_aliases",
        "native_transfer_lifecycle",
        "transfers",
    ] {
        let sql = format!("SELECT to_jsonb(t)::text FROM {table} t ORDER BY 1");
        rows.extend(
            sqlx::query_scalar::<_, String>(&sql)
                .fetch_all(&mut *db)
                .await?,
        );
    }
    Ok(rows)
}

// These fixtures have one eventual join. Rebuild its aliases from the old
// grouped identity rule and the full ancestor set, without either new table.
async fn compare_reference(pool: &PgPool, hash: &str) -> Result<()> {
    let mut tx = pool.begin().await?;
    let actual = ledger(&mut tx).await?;
    sqlx::query("DELETE FROM native_transfer_result_aliases")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "WITH RECURSIVE repeated AS (
             SELECT deploy_id FROM native_transfer_calls WHERE event_index = 0
             GROUP BY deploy_id HAVING count(*) > 1
         ), ancestors(hash) AS (
             SELECT parent_hash FROM block_parents WHERE block_hash = $1
             UNION SELECT p.parent_hash FROM block_parents p JOIN ancestors a ON p.block_hash = a.hash
         )
         INSERT INTO native_transfer_result_aliases (result_id, call_id)
         SELECT r.id, dup.id FROM repeated d
         JOIN native_transfer_calls dup USING (deploy_id)
         JOIN native_transfer_calls c USING (deploy_id, event_index, return_channel)
         JOIN native_transfer_results r ON r.call_id = c.id
         JOIN ancestors x ON x.hash = dup.block_hash
         JOIN ancestors y ON y.hash = r.block_hash
         WHERE c.id <> dup.id",
    )
    .bind(hash)
    .execute(&mut *tx)
    .await?;
    ensure!(ledger(&mut tx).await? == actual, "ledger differs at {hash}");
    tx.rollback().await?;
    Ok(())
}

async fn checkpoints(pool: &PgPool) -> Result<Vec<(String, String, bool)>> {
    Ok(sqlx::query_as(
        "SELECT merge_hash,target_hash,reached FROM native_transfer_alias_reach ORDER BY 1,2",
    )
    .fetch_all(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn upgrade_and_repair_preserve_delayed_aliases_across_independent_merges() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator_through(migrate::BLOCK_DEPLOYMENT_COUNTS_VERSION)
            .run(pool)
            .await?;
        let db = Store::new(pool.clone(), 18, 0, Arc::default());
        let allowed = HashSet::new();
        for hash in ["a", "b"] {
            db.index_block(
                &block(hash, 1, &[], vec![deploy("same")]),
                Some(report(hash, "same", vec![call()])),
                &allowed,
            )
            .await?;
        }
        let mut reader = pool.acquire().await?;
        let before = ledger(&mut reader).await?;
        ensure!(crate::schema::validate(&mut reader).await.is_err());
        migrate::migrator().run(pool).await?;
        crate::schema::validate(&mut reader).await?;
        ensure!(ledger(&mut reader).await? == before);
        db.index_block(
            &block("result", 2, &["a"], vec![deploy("later")]),
            Some(report("result", "later", vec![response(true)])),
            &allowed,
        )
        .await?;
        // Each side has descendants. Neither unrelated merge may coalesce them.
        db.index_block(&block("tip", 2, &["b"], vec![]), None, &allowed)
            .await?;
        for (height, parent, x, y, merge) in [
            (3, "result", "x", "y", "first"),
            (3, "tip", "u", "v", "other"),
            (5, "first", "xx", "yy", "second"),
        ] {
            for id in [x, y] {
                db.index_block(&block(id, height, &[parent], vec![]), None, &allowed)
                    .await?;
            }
            db.index_block(&block(merge, height + 1, &[x, y], vec![]), None, &allowed)
                .await?;
            compare_reference(pool, merge).await?;
        }
        let marks = checkpoints(pool).await?;
        ensure!(
            marks
                == [
                    ("other".into(), "b".into(), true),
                    ("other".into(), "result".into(), false),
                    ("second".into(), "b".into(), false),
                    ("second".into(), "result".into(), true),
                ],
            "{marks:?}"
        );
        let restarted = Store::new(pool.clone(), 18, 0, Arc::default());
        let join = block("join", 7, &["other", "second"], vec![]);
        restarted.index_block(&join, None, &allowed).await?;
        ensure!(checkpoints(pool).await?.is_empty());
        ensure!(aliased_calls(pool).await? == [("same".into(), "b".into(), "result".into())]);
        let joined = ledger(&mut reader).await?;
        for _ in 0..2 {
            restarted.repair_block(&join, None, &allowed).await?;
            compare_reference(pool, "join").await?;
            ensure!(ledger(&mut reader).await? == joined);
        }
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn repair_adds_new_targets_below_an_existing_checkpoint() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator().run(pool).await?;
        let db = Store::new(pool.clone(), 18, 0, Arc::default());
        let allowed = HashSet::new();
        for (hash, events) in [("a", vec![call(), response(true)]), ("b", vec![call()])] {
            db.index_block(
                &block(hash, 1, &[], vec![deploy("same")]),
                Some(report(hash, "same", events)),
                &allowed,
            )
            .await?;
        }
        db.index_block(&block("side", 2, &["b"], vec![]), None, &allowed)
            .await?;
        let deferred = db.clone().with_transfer_extraction(false);
        let sibling = |id| block(id, 2, &["a"], vec![deploy("new")]);
        for hash in ["u", "v"] {
            deferred.index_block(&sibling(hash), None, &allowed).await?;
        }
        db.index_block(&block("first", 3, &["u", "v"], vec![]), None, &allowed)
            .await?;
        ensure!(checkpoints(pool).await?.len() == 2);
        for (hash, events) in [("u", vec![call(), response(true)]), ("v", vec![call()])] {
            db.repair_block(&sibling(hash), Some(report(hash, "new", events)), &allowed)
                .await?;
        }
        for hash in ["x", "y"] {
            db.index_block(&block(hash, 4, &["first"], vec![]), None, &allowed)
                .await?;
        }
        db.index_block(&block("next", 5, &["x", "y"], vec![]), None, &allowed)
            .await?;
        ensure!(aliased_calls(pool).await? == [("new".into(), "v".into(), "u".into())]);
        compare_reference(pool, "next").await?;
        db.index_block(&block("join", 6, &["side", "next"], vec![]), None, &allowed)
            .await?;
        ensure!(aliased_calls(pool).await?.len() == 2);
        ensure!(checkpoints(pool).await?.is_empty());
        compare_reference(pool, "join").await
    })
    .await
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn queued_retries_see_late_ancestry_after_a_gap() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator().run(pool).await?;
        let queued = || Store::new(pool.clone(), 18, 0, Arc::default()).with_replay_queue(true);
        let db = queued();
        let allowed = HashSet::from(["gap".to_owned()]);
        for (hash, events) in [("a", vec![call(), response(true)]), ("b", vec![call()])] {
            db.index_block(&block(hash, 1, &[], vec![deploy("same")]), None, &allowed)
                .await?;
            let wire = report(hash, "same", events);
            db.publish_replay(
                hash,
                &db.replay_deploys(hash).await?,
                db.decode_trace(wire, hash, &["same"])?,
            )
            .await?;
        }
        for body in [
            block("side", 2, &["b"], vec![]),
            block("partial", 4, &["a", "gap"], vec![]),
            block("gap", 3, &["side"], vec![]),
        ] {
            let hash = body["blockInfo"]["blockHash"].as_str().unwrap();
            db.index_block(&body, None, &allowed).await?;
            db.publish_replay(hash, &[], vec![]).await?;
            ensure!(checkpoints(pool).await?.is_empty());
            ensure!(aliased_calls(pool).await?.is_empty());
        }
        let join = block("join", 5, &["partial", "a"], vec![]);
        db.index_block(&join, None, &allowed).await?;
        sqlx::raw_sql(
            "CREATE FUNCTION fail_ack() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'interrupted'; END $$;
             CREATE TRIGGER interrupt BEFORE DELETE ON transfer_replay_jobs
             FOR EACH ROW EXECUTE FUNCTION fail_ack()",
        )
        .execute(pool)
        .await?;
        ensure!(db.publish_replay("join", &[], vec![]).await.is_err());
        ensure!(aliased_calls(pool).await?.is_empty());
        sqlx::query("DROP TRIGGER interrupt ON transfer_replay_jobs")
            .execute(pool)
            .await?;
        queued().publish_replay("join", &[], vec![]).await?;
        ensure!(aliased_calls(pool).await? == [("same".into(), "b".into(), "a".into())]);
        compare_reference(pool, "join").await
    })
    .await
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn concurrent_zero_calls_register_a_repeat_only_for_distinct_inserts() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator().run(pool).await?;
        let db = Store::new(pool.clone(), 18, 0, Arc::default()).with_transfer_extraction(false);
        for hash in ["a", "b"] {
            db.index_block(&block(hash, 1, &[], vec![deploy("same")]), None, &HashSet::new())
                .await?;
        }
        let insert = "INSERT INTO native_transfer_calls
             (id,block_hash,deploy_id,event_index,return_channel,requested_amount,token_decimals,timestamp)
             VALUES ($1,$1,'same',0,'ch','1',18,1)
             ON CONFLICT (id) DO UPDATE SET id=excluded.id";
        let mut first = pool.begin().await?;
        for _ in 0..2 {
            sqlx::query(insert).bind("a").execute(&mut *first).await?;
        }
        let repeats = "SELECT count(*) FROM native_transfer_repeated_deploys";
        ensure!(sqlx::query_scalar::<_, i64>(repeats).fetch_one(&mut *first).await? == 0);
        let release = async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE datname=current_database()
                     AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *first)
            .await?
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            first.commit().await
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(release, sqlx::query(insert).bind("b").execute(pool))
        })
        .await??;
        ensure!(sqlx::query_scalar::<_, i64>(repeats).fetch_one(pool).await? == 1);
        Ok(())
    })
    .await
}
