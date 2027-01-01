use super::*;
use crate::migrate;

async fn unresolved(pool: &PgPool, hash: &str) -> Result<i32> {
    Ok(sqlx::query_scalar(
        "SELECT unresolved_parents FROM transfer_replay_jobs WHERE block_hash=$1",
    )
    .bind(hash)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn upgrade_indexes_existing_dependencies_and_preserves_coverage() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator_through(migrate::BLOCK_DEPLOYMENT_COUNTS_VERSION)
            .run(pool)
            .await?;
        let error = crate::schema::validate(&mut *pool.acquire().await?)
            .await
            .unwrap_err();
        ensure!(error.to_string().contains("unresolved_parents"));
        let db = Store::new(pool.clone(), 18, 0, Arc::default()).with_replay_queue(true);
        for body in [
            block("a", 1, &[], vec![]),
            block("b", 1, &[], vec![]),
            block("merge", 2, &["a", "b"], vec![]),
            block("after", 3, &["merge"], vec![]),
            block("late", 3, &[], vec![]),
        ] {
            db.index_block(&body, None, &HashSet::new()).await?;
        }
        db.advance_cursor(3).await?;
        sqlx::raw_sql(
            "UPDATE transfer_replay_jobs SET state='exhausted', attempts=5 WHERE block_hash='a';
             UPDATE transfer_replay_jobs SET state='gone', failure='gone' WHERE block_hash='b';
             UPDATE transfer_replay_jobs SET attempts=1 WHERE block_hash='late'",
        )
        .execute(pool)
        .await?;
        migrate::migrator().run(pool).await?;
        crate::schema::validate(&mut *pool.acquire().await?).await?;
        ensure!(unresolved(pool, "merge").await? == 2);
        ensure!(unresolved(pool, "after").await? == 1);
        ensure!(db.ready_replays(&[], 1).await? == ["late"]);
        ensure!(db.ready_replays(&["late".into()], 1).await?.is_empty());
        let status = replay::status(pool).await?;
        ensure!(
            status["pending"] == 3
                && status["blocked"] == 2
                && status["stopped"] == 2
                && status["retrying"] == 1
                && status["first_pending"] == 1
                && status["complete_through"] == 0
                && status["sample"][0]["attempts"] == 5
                && status["sample"][1]["failure"] == "gone"
                && status["sample"][2]["blocked"] == true,
            "{status}"
        );
        db.publish_replay("late", &[], vec![]).await?;
        replay::requeue(pool, "a").await?;
        replay::requeue(pool, "b").await?;
        ensure!(unresolved(pool, "merge").await? == 2);
        ensure!(db.publish_replay("merge", &[], vec![]).await? == replay::PublishOutcome::Blocked);

        // Rollback must restore the parent and the blocked child atomically.
        let mut tx = pool.begin().await?;
        sqlx::query("DELETE FROM transfer_replay_jobs WHERE block_hash='a'")
            .execute(&mut *tx)
            .await?;
        tx.rollback().await?;
        ensure!(unresolved(pool, "merge").await? == 2);
        let mut tx = pool.begin().await?;
        sqlx::query("DELETE FROM transfer_replay_jobs WHERE block_hash='a'")
            .execute(&mut *tx)
            .await?;
        // The second parent waits for the same merge row before publication.
        let first = async {
            wait_for_blocked_session(&mut tx).await?;
            tx.commit().await?;
            Ok(())
        };
        timeout(Duration::from_secs(10), async {
            tokio::try_join!(first, db.publish_replay("b", &[], vec![]))
        })
        .await??;
        ensure!(unresolved(pool, "merge").await? == 0);
        let status = replay::status(pool).await?;
        ensure!(status["complete_through"] == 1 && status["blocked"] == 1);
        let fresh = Store::new(pool.clone(), 18, 0, Arc::default()).with_replay_queue(true);
        for hash in ["merge", "after"] {
            ensure!(fresh.ready_replays(&[], 1).await? == [hash]);
            fresh.publish_replay(hash, &[], vec![]).await?;
        }
        ensure!(replay::status(pool).await?["complete_through"] == 3);
        Ok(())
    })
    .await
}

// Wait for an actual lock conflict so scheduling delays cannot hide a race.
async fn wait_for_blocked_session(db: &mut PgConnection) -> Result<()> {
    while !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT FROM pg_locks WHERE NOT granted
         AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
    )
    .fetch_one(&mut *db)
    .await?
    {
        sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn concurrent_enqueue_and_parent_completion_cannot_strand_a_child() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator().run(pool).await?;
        let store = Store::new(pool.clone(), 18, 0, Arc::default()).with_replay_queue(true);
        let allowed = HashSet::new();
        let parent = block("parent", 1, &[], vec![deploy("shared")]);
        store.index_block(&parent, None, &allowed).await?;

        // The worker locked its job first. It must still be able to lock the
        // deployment while the child with the same deploy waits to enqueue.
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT FROM transfer_replay_jobs WHERE block_hash='parent' FOR UPDATE")
            .execute(&mut *tx)
            .await?;
        let complete = async {
            wait_for_blocked_session(&mut tx).await?;
            sqlx::query("SELECT FROM deployments WHERE deploy_id='shared' FOR UPDATE NOWAIT")
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM transfer_replay_jobs WHERE block_hash='parent'")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(())
        };
        let child = block("child", 2, &["parent"], vec![deploy("shared")]);
        timeout(Duration::from_secs(10), async {
            tokio::try_join!(complete, store.index_block(&child, None, &allowed))
        })
        .await??;
        ensure!(store.ready_replays(&[], 1).await? == ["child"]);

        // Reverse the order. The worker must discover a child that was still
        // invisible when its SELECT FOR UPDATE began.
        let source = block("source", 1, &[], vec![]);
        store.index_block(&source, None, &allowed).await?;
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(
            "INSERT INTO blocks(block_hash,block_number,timestamp,proposer,finalization_status)
             VALUES ('target',2,1002,'validator','finalized');
             INSERT INTO block_parents(block_hash,parent_hash) VALUES ('target','source')",
        )
        .execute(&mut *tx)
        .await?;
        deferred::enqueue(&mut tx, "target", 2, &[]).await?;
        let enqueue = async {
            wait_for_blocked_session(&mut tx).await?;
            tx.commit().await?;
            Ok(())
        };
        timeout(Duration::from_secs(10), async {
            tokio::try_join!(enqueue, store.publish_replay("source", &[], vec![]))
        })
        .await??;
        ensure!(unresolved(pool, "target").await? == 0);
        ensure!(store.ready_replays(&["child".into()], 1).await? == ["target"]);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "uses a disposable PostgreSQL database and a loopback observer"]
async fn late_parent_defers_a_selected_child_without_spending_an_attempt() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator().run(pool).await?;
        let metrics = Arc::new(Metrics::default());
        let db = Store::new(pool.clone(), 18, 0, metrics.clone()).with_replay_queue(true);
        let settings = Settings::new(1, 65536, 1, 1 << 20)?;
        let child = block("child", 2, &["parent"], vec![deploy("d")]);
        db.index_block(&child, None, &HashSet::from(["parent".into()]))
            .await?;
        let selected = db.ready_replays(&[], 1).await?;
        ensure!(selected == ["child"]);
        let before = replay::status(pool).await?;
        let rows = vec![(child, report("child", "d", vec![call(), response(true)]))];
        let (node, server) = observer(source(&rows, Duration::ZERO)).await?;

        // The dispatcher already picked the child when the parent arrived.
        db.index_block(&block("parent", 1, &[], vec![]), None, &HashSet::new())
            .await?;
        let generation = metrics.generation.load(Ordering::Acquire);
        replay::attempt(&db, &node, &metrics, &selected[0], settings).await?;
        let status = replay::status(pool).await?;
        let job = &status["sample"][1];
        ensure!(
            job["block_hash"] == "child"
                && job["blocked"] == true
                && job["state"] == "pending"
                && job["attempts"] == 0
                && job["failure"].is_null()
                && job["next_attempt"] == before["sample"][0]["next_attempt"],
            "{status}"
        );
        ensure!(metrics.generation.load(Ordering::Acquire) == generation);
        ensure!(db.ready_replays(&[], 1).await? == ["parent"]);
        replay::attempt(&db, &node, &metrics, "parent", settings).await?;
        ensure!(db.ready_replays(&[], 1).await? == ["child"]);
        replay::attempt(&db, &node, &metrics, "child", settings).await?;
        server.abort();
        replay::ensure_drained(pool).await?;
        let transfers: Vec<String> = sqlx::query_scalar("SELECT deploy_id FROM transfers")
            .fetch_all(pool)
            .await?;
        ensure!(transfers == ["d"]);
        ensure!(
            metrics
                .encode()?
                .contains("indexer_transfers_extracted_total 1\n")
        );
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn late_sibling_sharing_a_deploy_and_child_cannot_deadlock_replay() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator().run(pool).await?;
        let db = Store::new(pool.clone(), 18, 0, Arc::default()).with_replay_queue(true);
        let allowed = HashSet::from(["b".into()]);
        let sibling = |id| block(id, 1, &[], vec![deploy("shared")]);
        db.index_block(&sibling("a"), None, &allowed).await?;
        db.index_block(&block("child", 2, &["a", "b"], vec![]), None, &allowed)
            .await?;

        // Pause the worker after it locks the shared deployment, just before
        // the DELETE trigger decrements the child's parent count.
        sqlx::raw_sql(
            "CREATE FUNCTION pause_ack() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN PERFORM pg_advisory_xact_lock(14852,10001); RETURN OLD; END $$;
             CREATE TRIGGER pause_ack BEFORE DELETE ON transfer_replay_jobs
             FOR EACH ROW WHEN (OLD.block_hash='a') EXECUTE FUNCTION pause_ack()",
        )
        .execute(pool)
        .await?;
        let mut gate = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(14852,10001)")
            .execute(&mut *gate)
            .await?;
        let deploys = db.replay_deploys("a").await?;
        let wire = report("a", "shared", vec![call(), response(true)]);
        let events = db.decode_trace(wire, "a", &["shared"])?;
        let (start, go) = tokio::sync::oneshot::channel();
        let writer = async {
            go.await?;
            db.index_block(&sibling("b"), None, &allowed).await
        };
        let release = async {
            wait_for_blocked_session(&mut gate).await?;
            start.send(()).unwrap();
            // The late sibling now waits on the worker. Before the fix it
            // held the child and waited on the deployment in reverse order.
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM pg_locks worker, pg_locks writer
                 WHERE NOT worker.granted AND NOT writer.granted
                   AND pg_backend_pid()=ANY(pg_blocking_pids(worker.pid))
                   AND worker.pid=ANY(pg_blocking_pids(writer.pid)))",
            )
            .fetch_one(&mut *gate)
            .await?
            {
                sleep(Duration::from_millis(5)).await;
            }
            gate.commit().await?;
            Ok(())
        };
        timeout(Duration::from_secs(10), async {
            tokio::try_join!(release, db.publish_replay("a", &deploys, events), writer)
        })
        .await??;
        ensure!(unresolved(pool, "child").await? == 1);
        ensure!(db.ready_replays(&[], 1).await? == ["b"]);
        let deploys = db.replay_deploys("b").await?;
        let wire = report("b", "shared", vec![call()]);
        let events = db.decode_trace(wire, "b", &["shared"])?;
        db.publish_replay("b", &deploys, events).await?;
        ensure!(db.ready_replays(&[], 1).await? == ["child"]);
        db.publish_replay("child", &[], vec![]).await?;
        ensure!(aliased_calls(pool).await? == [("shared".into(), "b".into(), "a".into())]);
        Ok(())
    })
    .await
}
