use super::*;
use crate::migrate;
use std::time::Duration;

mod benchmark;

fn batch(n: usize) -> Vec<Value> {
    (0..n).map(|i| deploy(&format!("deploy-{i}"))).collect()
}

async fn check_counts(db: &mut PgConnection, expected: &[(&str, i32)]) -> Result<()> {
    let rows: Vec<(String, i32, i32)> = sqlx::query_as(
        "SELECT b.block_hash, b.deployment_count, count(d.deploy_id)::integer
         FROM blocks b LEFT JOIN deployments d USING (block_hash)
         GROUP BY b.block_hash ORDER BY b.block_hash",
    )
    .fetch_all(db)
    .await?;
    ensure!(
        rows.iter()
            .map(|(hash, stored, assigned)| (hash.as_str(), stored, assigned))
            .eq(expected.iter().map(|(hash, n)| (*hash, n, n))),
        "expected {expected:?}, got (hash, stored, assigned) {rows:?}"
    );
    Ok(())
}

// The writer skips known blocks. Exercise the trigger on those blocks inside
// the caller's transaction without re-encoding a protocol-specific deploy.
async fn reassign_shared(db: &mut PgConnection, hash: &str) -> Result<()> {
    let result = sqlx::query(
        "INSERT INTO deployments (deploy_id, block_hash, block_number, deployer,
                                  deployer_address, term, timestamp, sig)
         SELECT d.deploy_id, b.block_hash, b.block_number, d.deployer,
                d.deployer_address, d.term, d.timestamp, d.sig
         FROM deployments d JOIN blocks b ON b.block_hash = $1
         WHERE d.deploy_id = 'shared'
         ON CONFLICT (deploy_id) DO UPDATE SET
             block_hash = EXCLUDED.block_hash, block_number = EXCLUDED.block_number",
    )
    .bind(hash)
    .execute(db)
    .await?;
    ensure!(
        result.rows_affected() == 1,
        "missing deploy or block {hash}"
    );
    Ok(())
}

async fn upsert_range(db: &mut PgConnection, hash: &str, first: i32, last: i32) -> Result<()> {
    sqlx::query(
        "INSERT INTO deployments (deploy_id, block_hash, block_number, deployer,
                                  deployer_address, term, timestamp, sig)
         SELECT 'deploy-' || i, b.block_hash, b.block_number, 'sender',
                'address', 'Nil', 7, 'deploy-' || i
         FROM blocks b CROSS JOIN generate_series($2::integer,$3::integer) i
         WHERE b.block_hash=$1
         ON CONFLICT (deploy_id) DO UPDATE SET
             block_hash = EXCLUDED.block_hash, block_number = EXCLUDED.block_number",
    )
    .bind(hash)
    .bind(first)
    .bind(last)
    .execute(db)
    .await?;
    Ok(())
}

// Inserting the sibling takes the height lock via the blocks trigger. Wait
// until the other session is blocked on it before moving the deployments out of A.
async fn reassign_during_finalization(
    finalize: impl AsyncFnOnce(&Store) -> Result<()>,
) -> Result<()> {
    with_database(async |pool| {
        migrate::migrator().run(pool).await?;
        let store = Store::new(pool.clone(), 18, 0, Arc::default()).with_transfer_extraction(false);
        let a = block("a", 1, &[], batch(513));
        store.index_block(&a, None, &HashSet::new()).await?;

        let mut tx = pool.begin().await?;
        sqlx::query(
            "INSERT INTO blocks (block_hash, block_number, timestamp, proposer, finalization_status)
             VALUES ('b', 1, 1002, 'validator', 'unfinalized')",
        )
        .execute(&mut *tx)
        .await?;
        let writer = async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype = 'advisory'
                 AND NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *tx)
            .await?
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            upsert_range(&mut tx, "b", 0, 511).await?;
            upsert_range(&mut tx, "b", 512, 512).await?;
            tx.commit().await?;
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(finalize(&store), writer)
        })
        .await
        .context("finalization and deployment reassignment did not complete")??;

        let mut db = pool.acquire().await?;
        check_counts(&mut db, &[("a", 0), ("b", 513)]).await?;
        let height: (String, i32, i32) = sqlx::query_as(
            "SELECT b.finalization_status, h.block_count, h.finalized_count
             FROM blocks b JOIN block_heights h ON h.height = b.block_number
             WHERE b.block_hash = 'a'",
        )
        .fetch_one(&mut *db)
        .await?;
        ensure!(height == ("finalized".to_owned(), 2, 1), "{height:?}");
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn finality_sweep_waits_for_deployment_reassignment() -> Result<()> {
    reassign_during_finalization(async |store| {
        ensure!(store.set_finalized(&["a".to_owned()]).await? == 1);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn known_block_update_waits_for_deployment_reassignment() -> Result<()> {
    reassign_during_finalization(async |store| {
        let mut a = block("a", 1, &[], batch(513));
        a["blockInfo"]["isFinalized"] = json!(true);
        ensure!(!store.index_block(&a, None, &HashSet::new()).await?.inserted);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn deployment_counts_follow_the_writer_and_rollback() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator().run(pool).await?;
        let store = Store::new(pool.clone(), 18, 0, Arc::default()).with_transfer_extraction(false);
        let allowed = HashSet::new();
        let a = block("a", 1, &[], vec![deploy("shared")]);
        let b = block("b", 1, &[], vec![deploy("shared"), deploy("stays")]);
        let c = block("c", 2, &["b"], vec![deploy("shared")]);
        let mut db = pool.acquire().await?;
        store.index_block(&a, None, &allowed).await?;
        check_counts(&mut db, &[("a", 1)]).await?;
        store.index_block(&b, None, &allowed).await?;
        check_counts(&mut db, &[("a", 0), ("b", 2)]).await?;
        ensure!(!store.index_block(&b, None, &allowed).await?.inserted);
        reassign_shared(&mut db, "b").await?;
        check_counts(&mut db, &[("a", 0), ("b", 2)]).await?;
        store.index_block(&c, None, &allowed).await?;
        let committed = [("a", 0), ("b", 1), ("c", 1)];
        check_counts(&mut db, &committed).await?;

        let mut tx = db.begin().await?;
        reassign_shared(&mut tx, "a").await?;
        check_counts(&mut tx, &[("a", 1), ("b", 1), ("c", 0)]).await?;

        // HTTP reads on a separate connection must still see the committed owner.
        let (base, server) = serve_api(&store, None).await?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?;
        let get = async |path: &str| {
            client
                .get(format!("{base}/{path}"))
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await
        };
        let list = get("blocks").await?;
        let detail = get("blocks/2").await?;
        let owner = get("deployments/shared").await?;
        server.abort();
        let rows = list["blocks"].as_array().context("missing block list")?;
        ensure!(rows.len() == committed.len());
        for (hash, n) in committed {
            ensure!(
                rows.iter()
                    .any(|row| row["block_hash"] == hash && row["deployment_count"] == n),
                "{list}"
            );
        }
        ensure!(owner["block_hash"] == "c" && detail["block_hash"] == "c");
        ensure!(
            detail["deployment_count"] == 1 && detail["deployments"][0]["deploy_id"] == "shared"
        );
        tx.rollback().await?;
        check_counts(&mut db, &committed).await?;
        sqlx::query("DELETE FROM deployments WHERE deploy_id='shared'")
            .execute(&mut *db)
            .await?;
        check_counts(&mut db, &[("a", 0), ("b", 1), ("c", 0)]).await
    })
    .await
}

async fn drift(db: &mut PgConnection) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT b.block_hash FROM blocks b LEFT JOIN deployments d USING (block_hash)
         WHERE b.block_number BETWEEN 1 AND 2
         GROUP BY b.block_hash, b.deployment_count
         HAVING b.deployment_count IS DISTINCT FROM count(d.deploy_id)
         ORDER BY b.block_hash LIMIT 50",
    )
    .fetch_all(db)
    .await?)
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn upgrade_repairs_deployment_counts_with_an_active_reader() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator_through(migrate::TRANSFER_REPLAY_VERSION)
            .run(pool)
            .await?;
        let mut db = pool.acquire().await?;
        let error = crate::schema::validate(&mut db).await.unwrap_err();
        ensure!(error.to_string().contains("update_deployment_count"));

        let store = Store::new(pool.clone(), 18, 0, Arc::default()).with_transfer_extraction(false);
        for body in [
            block("a", 1, &[], vec![deploy("shared")]),
            block("b", 1, &[], vec![deploy("shared")]),
            block("c", 2, &["b"], vec![]),
        ] {
            store.index_block(&body, None, &HashSet::new()).await?;
        }
        sqlx::query("UPDATE blocks SET deployment_count = NULL WHERE block_hash = 'c'")
            .execute(&mut *db)
            .await?;

        let mut reader = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *reader)
            .await?;
        let before = drift(&mut reader).await?;
        ensure!(before == ["a", "b", "c"], "{before:?}");
        tokio::time::timeout(Duration::from_secs(5), migrate::migrator().run(&mut *db))
            .await
            .context("upgrade blocked by a read-only transaction")??;
        ensure!(drift(&mut reader).await? == before);
        reader.commit().await?;
        ensure!(drift(&mut db).await?.is_empty());
        crate::schema::validate(&mut db).await?;
        check_counts(&mut db, &[("a", 0), ("b", 1), ("c", 0)]).await?;
        reassign_shared(&mut db, "c").await?;
        check_counts(&mut db, &[("a", 0), ("b", 0), ("c", 1)]).await
    })
    .await
}

async fn block_updates(db: &mut PgConnection) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT n_tup_upd FROM pg_stat_xact_user_tables WHERE relid='blocks'::regclass",
    )
    .fetch_one(db)
    .await?)
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn batch_counts_follow_statement_deltas_across_the_writer_chunk_boundary() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator_through(migrate::BLOCK_DEPLOYMENT_COUNTS_VERSION)
            .run(pool)
            .await?;
        let mut db = pool.acquire().await?;
        let error = crate::schema::validate(&mut db).await.unwrap_err();
        ensure!(
            error
                .to_string()
                .contains("update_deployment_count_on_update")
        );

        let store = Store::new(pool.clone(), 18, 0, Arc::default()).with_transfer_extraction(false);
        store
            .index_block(&block("a", 1, &[], batch(513)), None, &HashSet::new())
            .await?;
        migrate::migrator().run(&mut *db).await?;
        crate::schema::validate(&mut db).await?;
        check_counts(&mut db, &[("a", 513)]).await?;
        for body in [
            block("b", 1, &[], batch(513)),
            block("c", 2, &["a", "b"], vec![]),
        ] {
            store.index_block(&body, None, &HashSet::new()).await?;
        }
        let committed = [("a", 0), ("b", 513), ("c", 0)];
        check_counts(&mut db, &committed).await?;

        let mut tx = db.begin().await?;
        upsert_range(&mut tx, "a", 0, 511).await?;
        ensure!(block_updates(&mut tx).await? == 2);
        check_counts(&mut tx, &[("a", 512), ("b", 1), ("c", 0)]).await?;
        upsert_range(&mut tx, "b", 0, 511).await?;
        upsert_range(&mut tx, "b", 0, 511).await?;
        ensure!(block_updates(&mut tx).await? == 4);
        check_counts(&mut tx, &committed).await?;

        // A single upsert moves 256 existing rows and inserts 256 new ones.
        upsert_range(&mut tx, "c", 257, 768).await?;
        ensure!(block_updates(&mut tx).await? == 7);
        let counts = [("a", 0), ("b", 257), ("c", 512)];
        check_counts(&mut tx, &counts).await?;
        sqlx::query(
            "UPDATE deployments SET block_hash=CASE block_hash WHEN 'b' THEN 'c' ELSE 'b' END,
                                    block_number=3-block_number
             WHERE deploy_id IN ('deploy-256','deploy-513')",
        )
        .execute(&mut *tx)
        .await?;
        ensure!(block_updates(&mut tx).await? == 7);
        check_counts(&mut tx, &counts).await?;
        sqlx::query("DELETE FROM deployments")
            .execute(&mut *tx)
            .await?;
        ensure!(block_updates(&mut tx).await? == 9);
        check_counts(&mut tx, &[("a", 0), ("b", 0), ("c", 0)]).await?;
        tx.rollback().await?;
        check_counts(&mut db, &committed).await
    })
    .await
}
