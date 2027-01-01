use super::*;
use crate::node::Profile;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

mod deployment_counts;
mod queue;
mod replay;

const PK: &str = "0479be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8";
const ADDR: &str = "1111PXDQTDEd4XNuX4YWoB6XeL7ssWvhePGD2XmkENkG5sHfAMW9Q";
#[test]
fn amounts_addresses_and_action_markers() {
    assert_eq!(asi_address(PK), ADDR);
    assert!(valid_vault_address(ADDR));
    assert!(!valid_vault_address(&format!("{ADDR}a")));
    assert_eq!(human("1", 18).unwrap(), "0.000000000000000001");
    assert!(human(&format!("{MAX_UINT}0"), 8).is_err());
    let quote = char::from(96);
    assert_eq!(
        classify::classify(&format!(
            r#"{quote}rho:system:pos{quote} /* /* nested */ @PoS!("bond") */ @PoS!("delegate")"#
        )),
        ("validator_operation", Some("pos_delegate"))
    );
    assert_eq!(
        classify::classify(r#"// @ASIVault!("findOrCreate") !("transfer")"#),
        ("smart_contract", None)
    );
}
fn block(id: &str, height: i64, parents: &[&str], deploys: Vec<Value>) -> Value {
    json!({"blockInfo":{"blockHash":id,"blockNumber":height,"timestamp":1000+height,"sender":"validator","parentsHashList":parents,"justifications":[{"validator":"validator"}]},"deploys":deploys})
}
fn deploy(id: &str) -> Value {
    json!({"sig":id,"term":"Nil","deployer":"sender","timestamp":7,"phloPrice":MAX_UINT})
}
fn report(hash: &str, deploy: &str, events: Vec<Value>) -> Vec<u8> {
    serde_json::to_vec(&json!({"type":"block-traces-report","report":{"blockInfo":{"blockHash":hash},"deploys":[{"deployInfo":{"sig":deploy},"report":[{"phase":"REPORT_PHASE_USER","events":events}]}]}})).unwrap()
}
fn expr(kind: &str, value: Value) -> Value {
    json!({"exprs":[{"expr_instance":{(kind):value}}]})
}
fn call() -> Value {
    let name = json!({"unforgeables":[{"unf_instance":{"GPrivateBody":{"id":hex::decode("72d0f333c719323406901bca34c2935e4d92c31402fa80a2c273422e923af550").unwrap()}}}]});
    json!({"Comm":{"consume":{"channels":[name]},"produces":[{"data":{"pars":[expr("GString",json!("sender")),{},expr("GString",json!("target")),expr("GInt",MAX_UINT.parse().unwrap()),{},{"channel":"result"}]}}]}})
}
fn result_tuple(success: bool, payload: Value) -> Value {
    json!({"Produce":{"channel":{"channel":"result"},"data":{"pars":[expr("ETupleBody",json!({"ps":[expr("GBool",json!(success)),payload]}))]}}})
}

fn response(success: bool) -> Value {
    result_tuple(success, json!({}))
}

fn refusal() -> Value {
    result_tuple(false, expr("GString", json!("Insufficient funds")))
}

fn bare_nil() -> Value {
    json!({"Produce":{"channel":{"channel":"result"},"data":{"pars":[{}]}}})
}

fn wallet_call() -> Value {
    let channel = json!({"unforgeables":[{"unf_instance":{"GPrivateBody":{"id":[69]}}}]});
    let payer = json!({"unforgeables":[{"unf_instance":{"GDeployerIdBody":{"public_key":hex::decode(PK).unwrap()}}}]});
    let slot = json!({"unforgeables":[{"unf_instance":{"GPrivateBody":{"id":vec![0xab;32]}}}]});
    let tuple = expr(
        "ETupleBody",
        json!({"ps":[payer,slot,expr("GInt",MAX_UINT.parse().unwrap())]}),
    );
    json!({"Comm":{"consume":{"channels":[channel]},"produces":[{"data":{"pars":[expr("GString",json!("transfer")),tuple,{"channel":"result"}]}}]}})
}

#[test]
fn wallet_calls_require_canary_user_execution() -> Result<()> {
    use crate::trace::{Event, decode};
    let wire = report("h", "d", vec![wallet_call()]);
    for profile in [
        Profile::Classic,
        Profile::Uint256,
        Profile::CostAccountedRho,
    ] {
        assert!(decode(profile, &wire, "h", &["d"])?[0].events.is_empty());
    }
    let parse = |value: &Value| decode(Profile::CaCanary, &serde_json::to_vec(value)?, "h", &["d"]);
    let mut trace: Value = serde_json::from_slice(&wire)?;
    let deploy = "/report/deploys/0";
    trace.pointer_mut(deploy).unwrap()["deployInfo"]["errored"] = json!(true);
    assert!(parse(&trace)?[0].events.is_empty());
    trace.pointer_mut(deploy).unwrap()["deployInfo"]["errored"] = json!(false);
    let phase = "/report/deploys/0/report/0/phase";
    *trace.pointer_mut(phase).unwrap() = json!("REPORT_PHASE_PRECHARGE");
    assert!(matches!(
        parse(&trace)?[0].events.as_slice(),
        [Event::Fee { .. }]
    ));
    *trace.pointer_mut(phase).unwrap() = json!("REPORT_PHASE_UNSPECIFIED");
    assert!(parse(&trace).is_err());
    let mut other = wallet_call();
    let pars = "/Comm/produces/0/data/pars";
    other.pointer_mut(pars).unwrap()[0] = expr("GString", json!("balance"));
    let other = report("h", "d", vec![other]);
    assert!(
        decode(Profile::CaCanary, &other, "h", &["d"])?[0]
            .events
            .is_empty()
    );
    let mut broken = wallet_call();
    broken
        .pointer_mut(pars)
        .unwrap()
        .as_array_mut()
        .unwrap()
        .pop();
    assert!(
        decode(
            Profile::CaCanary,
            &report("h", "d", vec![broken]),
            "h",
            &["d"]
        )
        .is_err()
    );
    let receipt = json!({"type":"block-traces-report","report":{"blockInfo":{"blockHash":"h"},"deploys":[{"deployInfo":{"sig":"d"},"offered":{"settlement":{"amount":42}}}]}});
    assert!(
        decode(
            Profile::CostAccountedRho,
            &serde_json::to_vec(&receipt)?,
            "h",
            &["d"]
        )
        .is_err()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
async fn postgres_atomicity_and_dag() -> Result<()> {
    with_database(exercise).await
}

#[tokio::test]
#[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
async fn postgres_native_genesis() -> Result<()> {
    with_database(genesis::check_native_genesis).await
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn canary_backfill_preserves_coverage_and_reported_costs() -> Result<()> {
    with_database(check_canary_backfill).await
}

async fn check_canary_backfill(pool: &PgPool) -> Result<()> {
    crate::migrate::migrator().run(pool).await?;
    let db = Store::new(pool.clone(), 18, 0, Arc::default())
        .with_profile(Profile::CaCanary)
        .with_transfer_extraction(false);
    let allowed = HashSet::new();
    let mut mint = deploy("mint");
    let term = format!(
        r#"new revGenesis(`rho:rev:genesis`), ret in {{ revGenesis!("mint", [("{ADDR}", 10)], *ret) }}"#
    );
    mint["term"] = json!(term);
    mint["timestamp"] = json!(1000);
    let mut root = block("root", 0, &[], vec![mint]);
    root["blockInfo"]["version"] = json!(7);
    db.index_block(&root, None, &allowed).await?;
    let mut first = block("a", 1, &["root"], vec![deploy("unknown"), deploy("known")]);
    first["blockInfo"]["version"] = json!(7);
    first["deploys"][0]["cost"] = json!(0);
    first["deploys"][1]["cost"] = json!(42);
    db.index_block(&first, None, &allowed).await?;
    let mut second = block("b", 2, &["a"], vec![deploy("legacy")]);
    second["blockInfo"]["version"] = json!(6);
    db.index_block(&second, None, &allowed).await?;
    db.advance_cursor(2).await?;
    let costs = async || {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT phlo_cost FROM deployments WHERE block_number>0 ORDER BY deploy_id",
        )
        .fetch_all(pool)
        .await
    };
    ensure!(costs().await? == [Some(42), Some(0), None]);
    let mints = async || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM transfers WHERE status='genesis_mint' AND amount_dust=10",
        )
        .fetch_one(pool)
        .await
    };
    ensure!(mints().await? == 1);

    // Simulate the old ledger, then interrupt the final write. Allocation
    // repair and placeholder removal must either both commit or neither.
    sqlx::raw_sql(
        "DELETE FROM transfers WHERE status='genesis_mint';
         DELETE FROM deployments WHERE deployment_type='genesis_mint';
         UPDATE deployments SET phlo_cost=0 WHERE deploy_id='unknown';
         INSERT INTO network_metrics_buckets(bucket_start,bucket_end,deployments_count,transfers_count)
             VALUES(to_timestamp(1),to_timestamp(2),1,0),(to_timestamp(2),to_timestamp(3),9,7);
         INSERT INTO network_tps_seconds(second_start,deployments_count)
             VALUES(to_timestamp(1),1),(to_timestamp(2),9);
         ALTER TABLE deployments ADD CONSTRAINT stop_backfill CHECK (phlo_cost IS NOT NULL);",
    )
    .execute(pool)
    .await?;
    let rollups = async || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT b.deployments_count,b.transfers_count,s.deployments_count
         FROM network_metrics_buckets b JOIN network_tps_seconds s ON s.second_start=b.bucket_start
         ORDER BY b.bucket_start",
        )
        .fetch_all(pool)
        .await
    };
    ensure!(db.backfill_ca_canary(&root).await.is_err());
    ensure!(rollups().await? == [(1, 0, 1), (9, 7, 9)]);
    ensure!(mints().await? == 0 && costs().await? == [Some(42), Some(0), Some(0)]);
    sqlx::query("ALTER TABLE deployments DROP CONSTRAINT stop_backfill")
        .execute(pool)
        .await?;
    ensure!(
        db.clone()
            .with_profile(Profile::Uint256)
            .backfill_ca_canary(&root)
            .await
            .is_err()
    );
    ensure!(db.backfill_ca_canary(&first).await.is_err());
    for _ in 0..2 {
        db.backfill_ca_canary(&root).await?;
        ensure!(mints().await? == 1 && costs().await? == [Some(42), Some(0), None]);
        ensure!(rollups().await? == [(2, 1, 2), (9, 7, 9)]);
        ensure!(db.cursor().await? == Some(2));
        ensure!(db.state("transfer_unverified_from").await?.as_deref() == Some("1"));
    }
    Ok(())
}

async fn with_database(test: impl AsyncFnOnce(&PgPool) -> Result<()>) -> Result<()> {
    static NEXT_TEST_DB: AtomicU64 = AtomicU64::new(0);
    let url = std::env::var("INDEXER_STORAGE_TEST_ADMIN_URL")?;
    let opts = PgConnectOptions::from_str(&url)?;
    ensure!(
        matches!(opts.get_host(), "127.0.0.1" | "localhost" | "::1")
            || opts.get_host().starts_with('/'),
        "local test PostgreSQL required"
    );
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(opts.clone())
        .await?;
    let name = format!(
        "indexer_storage_test_{}_{}_{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
        NEXT_TEST_DB.fetch_add(1, Ordering::Relaxed)
    );
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await?;
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(opts.database(&name))
        .await?;
    let run = test(&pool).await;
    pool.close().await;
    let cleanup = sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&admin)
        .await;
    match (run, cleanup) {
        (result, Ok(_)) => result,
        (Ok(()), Err(cleanup)) => Err(cleanup.into()),
        (Err(test), Err(cleanup)) => {
            Err(test.context(format!("also failed to drop {name}: {cleanup}")))
        }
    }
}

async fn seed_pending(store: &Store) -> Result<crate::pending::Diagnostics> {
    use crate::pending;

    // Both signatures are still in the buffer, but "same" was already indexed.
    let data = json!({"totalAvailable":2, "deploys":[
        {"deploy":{"sig":"ab", "validAfterBlockNumber":9007199254740991i64}, "isRejected":false},
        {"deploy":{"sig":"same", "validAfterBlockNumber":120}, "isRejected":false}
    ]});
    let snapshot = pending::Snapshot::new(data, None)?;
    let poll = pending::merge(&mut [None], vec![Ok(snapshot)], true);
    store
        .replace_pending(&poll.rows, r#"{"total_available":2}"#)
        .await?;
    let diagnostics = pending::Diagnostics::default();
    diagnostics.publish(Some(poll.view));
    Ok(diagnostics)
}

async fn serve_api(
    store: &Store,
    diagnostics: Option<crate::pending::Diagnostics>,
) -> Result<(String, tokio::task::AbortHandle)> {
    use crate::{api, config::Config, node::NodeClient};
    use std::time::Duration;

    let app = api::router(
        store.pool.clone(),
        NodeClient::new(
            "127.0.0.1",
            1,
            1,
            Profile::Classic,
            Duration::from_secs(1),
            1024,
        )?,
        Arc::new(Metrics::default()),
        &Config::from_env()?,
        diagnostics,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/api", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((base, server.abort_handle()))
}

async fn check_pending_height(store: &Store) -> Result<()> {
    let diagnostics = seed_pending(store).await?;
    let (base, server) = serve_api(store, Some(diagnostics)).await?;
    let base = format!("{base}/pending-deploys");
    let http = reqwest::Client::builder().no_proxy().build()?;
    let included = http.get(format!("{base}/same/height")).send().await?;
    let absent = http.get(format!("{base}/cd/height")).send().await?;
    let response = http.get(format!("{base}/ab/height")).send().await?;
    server.abort();
    for reply in [&included, &absent, &response] {
        ensure!(reply.headers()[reqwest::header::CACHE_CONTROL] == "no-store");
    }
    ensure!(included.status() == reqwest::StatusCode::NOT_FOUND);
    ensure!(absent.status() == reqwest::StatusCode::NOT_FOUND);
    let value: Value = response.error_for_status()?.json().await?;
    ensure!(value["earliest_possible_height"] == "9007199254740992");
    ensure!(value["defer_reason"] == "unknown");
    ensure!(!value.to_string().contains("127.0.0.1"));
    Ok(())
}

/// Merge aliases as (deploy, call block, result block), ordered for comparison.
async fn aliased_calls(pool: &PgPool) -> Result<Vec<(String, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT c.deploy_id,c.block_hash,r.block_hash
         FROM native_transfer_result_aliases a
         JOIN native_transfer_calls c ON c.id=a.call_id
         JOIN native_transfer_results r ON r.id=a.result_id
         ORDER BY c.deploy_id,c.block_hash,r.block_hash",
    )
    .fetch_all(pool)
    .await?)
}
async fn exercise(pool: &PgPool) -> Result<()> {
    let error = crate::schema::validate(&mut *pool.acquire().await?)
        .await
        .unwrap_err();
    ensure!(
        error.to_string().contains("schema baseline"),
        "unexpected empty database error: {error}"
    );
    {
        let mut connection = pool.acquire().await?;
        crate::migrate::migrator().run(&mut *connection).await?;
    }
    crate::schema::tests::check_baseline(pool).await?;
    if let Some(path) = std::env::var_os("INDEXER_STORAGE_REFERENCE_FIXTURE") {
        return compare_python(pool, &serde_json::from_slice(&std::fs::read(path)?)?).await;
    }
    let store = Store::new(pool.clone(), 18, 0, Arc::default());
    let allowed = HashSet::new();
    let mut genesis = block(
        "root",
        0,
        &[],
        vec![
            json!({"sig":"gen","term":format!("initVault!(*vault, addr, initialBalance) match [(\"{ADDR}\", 1n),(\"{ADDR}\", 1n)] {{ vaults =>")}),
        ],
    );
    genesis["blockInfo"]["bonds"] =
        json!([{"validator":PK,"stake":"123456789012345678901234567890"}]);
    ensure!(store.index_block(&genesis, None, &allowed).await?.transfers == 3);
    let balances: i64 = sqlx::query_scalar("SELECT count(*) FROM balance_states")
        .fetch_one(pool)
        .await?;
    ensure!(balances == 3);
    let a = block("a", 1, &["root"], vec![deploy("same")]);
    let b = block("b", 1, &["root"], vec![deploy("same")]);
    ensure!(
        store
            .index_block(&a, Some(report("a", "same", vec![call()])), &allowed)
            .await?
            .transfers
            == 0
    );
    ensure!(
        store
            .index_block(&b, Some(report("b", "same", vec![call()])), &allowed)
            .await?
            .transfers
            == 0
    );
    let sibling = block("s", 1, &["root"], vec![deploy("unrelated")]);
    ensure!(
        store
            .index_block(
                &sibling,
                Some(report("s", "unrelated", vec![response(true)])),
                &allowed
            )
            .await?
            .transfers
            == 0
    );
    let complete = block("c", 2, &["a"], vec![deploy("later")]);
    ensure!(
        store
            .index_block(
                &complete,
                Some(report("c", "later", vec![response(true)])),
                &allowed
            )
            .await?
            .transfers
            == 1
    );
    let merge = block("m", 3, &["b", "c"], vec![]);
    ensure!(store.index_block(&merge, None, &allowed).await?.inserted);
    let expected = [("same".to_owned(), "b".to_owned(), "c".to_owned())];
    let aliases = aliased_calls(pool).await?;
    ensure!(
        aliases.as_slice() == expected,
        "the replay on branch b must alias its unanswered call to the result on branch c: {aliases:?}"
    );
    let non_repeated: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM native_transfer_result_aliases a
         JOIN native_transfer_calls c ON c.id=a.call_id WHERE c.deploy_id<>'same'",
    )
    .fetch_one(pool)
    .await?;
    ensure!(
        non_repeated == 0,
        "non-repeated deploys must not be aliased"
    );
    let self_alias: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM native_transfer_result_aliases a
         JOIN native_transfer_results r ON r.id=a.result_id WHERE r.call_id=a.call_id",
    )
    .fetch_one(pool)
    .await?;
    ensure!(self_alias == 0, "a call must never alias its own result");
    let row:(String,String,i32,i64,Option<String>)=sqlx::query_as("SELECT amount_dust::text,amount_asi::text,event_index,timestamp,from_public_key FROM transfers WHERE deploy_id='later'").fetch_one(pool).await?;
    let stored_scaled = format!("{}{}", human(MAX_UINT, 18)?, "0".repeat(77 - 18));
    ensure!(
        row == (
            MAX_UINT.to_owned(),
            stored_scaled,
            0,
            1002,
            Some("sender".into())
        ),
        "unexpected successful movement {row:?}"
    );
    let mut known = complete.clone();
    known["blockInfo"]["isFinalized"] = json!(true);
    known["blockInfo"]["blockSize"] = json!("321");
    ensure!(!store.index_block(&known, None, &allowed).await?.inserted);
    ensure!(!store.index_block(&complete, None, &allowed).await?.inserted);
    let status: (String, i64) =
        sqlx::query_as("SELECT finalization_status,block_size FROM blocks WHERE block_hash='c'")
            .fetch_one(pool)
            .await?;
    ensure!(status == ("finalized".to_owned(), 321));
    let invalid = block("bad", 4, &["m"], vec![deploy("rollback")]);
    let mut events = vec![];
    for _ in 0..513 {
        events.extend([call(), response(true)]);
    }
    events.push(response(true));
    ensure!(
        store
            .index_block(&invalid, Some(report("bad", "rollback", events)), &allowed)
            .await
            .is_err()
    );
    ensure!(!store.has_block("bad").await?);
    ensure!(store.index_block(&invalid, None, &allowed).await.is_err());
    let orphan = block("orphan", 4, &["absent"], vec![]);
    ensure!(store.missing_parents(&orphan, &allowed).await? == ["absent"]);
    ensure!(
        store
            .index_block(&orphan, None, &allowed)
            .await
            .unwrap_err()
            .is::<MissingParents>()
    );
    store
        .index_block(&orphan, None, &HashSet::from(["absent".into()]))
        .await?;
    store.advance_cursor(3).await?;
    store.advance_cursor(2).await?;
    ensure!(store.cursor().await? == Some(3));
    ensure!(store.set_finalized(&["m".to_owned()]).await? == 1);
    ensure!(store.set_finalized(&["m".to_owned()]).await? == 0);
    let mismatches = store
        .verify_main_chain(
            &[
                json!({"blockNumber":1,"blockHash":"b"}),
                json!({"blockNumber":2,"blockHash":"wrong"}),
            ],
            3,
        )
        .await?;
    ensure!(mismatches == [(2, "wrong".into())]);
    store
        .refresh_validators(
            &[json!({"validator":PK,"stake":"44"})],
            Some(&[json!({"validator":PK})]),
            3,
        )
        .await?;
    store
        .refresh_validators(&[json!({"validator":PK,"stake":"55"})], None, 3)
        .await?;
    let active: (String, String) =
        sqlx::query_as("SELECT status,total_stake::text FROM validators WHERE public_key=$1")
            .bind(PK)
            .fetch_one(pool)
            .await?;
    ensure!(active == ("active".into(), "55".into()));
    store
        .record_epoch(
            &json!({"current_epoch":1,"epoch_length":50,"blocks_until_next_epoch":47}),
            3,
            1,
        )
        .await?;
    store
        .record_network_stats(&json!({"status":"healthy","participation_rate":12.5}), 3)
        .await?;
    let mut p = deploy("p");
    store
        .replace_pending(&[p.clone()], r#"{"total_available":1}"#)
        .await?;
    p["isRejected"] = json!(true);
    store
        .replace_pending(&[p], r#"{"total_available":1}"#)
        .await?;
    let rejected: bool =
        sqlx::query_scalar("SELECT is_rejected FROM pending_deploys WHERE sig='p'")
            .fetch_one(pool)
            .await?;
    ensure!(rejected);
    check_pending_height(&store).await?;
    store.clear_pending().await?;
    ensure!(store.state("pending_deploys_status").await?.is_none());
    // Historical replay uses the stored precision and leaves the cursor and branch owner intact.
    let repair = Store::new(pool.clone(), 8, 0, Arc::default());
    for (id, parent) in [("i1", "a"), ("i2", "b")] {
        let body = block(id, 2, &[parent], vec![deploy("immediate")]);
        let wire = report(id, "immediate", vec![call(), response(true)]);
        // The parent has an unanswered call, so these independent siblings use a separate channel.
        let wire =
            String::from_utf8(wire)?.replace("\"channel\":\"result\"", "\"channel\":\"immediate\"");
        store
            .index_block(&body, Some(wire.into_bytes()), &allowed)
            .await?;
    }
    let unchanged = "SELECT jsonb_build_array(
        (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.id) FROM transfers t),
        (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.call_id,t.result_id) FROM native_transfer_lifecycle t),
        (SELECT jsonb_agg(to_jsonb(b) ORDER BY b.id) FROM balance_states b),
        (SELECT jsonb_agg(to_jsonb(d) ORDER BY d.deploy_id) FROM deployments d WHERE d.block_number=0)
    )::text";
    let before: String = sqlx::query_scalar(unchanged).fetch_one(pool).await?;
    for _ in 0..2 {
        repair.repair_block(&genesis, None, &allowed).await?;
        for (body, deployment, events) in [
            (&a, "same", vec![call()]),
            (&b, "same", vec![call()]),
            (&complete, "later", vec![response(true)]),
        ] {
            repair
                .repair_block(
                    body,
                    Some(report(
                        required(&body["blockInfo"], "blockHash")?,
                        deployment,
                        events,
                    )),
                    &allowed,
                )
                .await?;
        }
        repair.repair_block(&merge, None, &allowed).await?;
        for (id, parent) in [("i1", "a"), ("i2", "b")] {
            let body = block(id, 2, &[parent], vec![deploy("immediate")]);
            let wire = String::from_utf8(report(id, "immediate", vec![call(), response(true)]))?
                .replace("\"channel\":\"result\"", "\"channel\":\"immediate\"");
            repair
                .repair_block(&body, Some(wire.into_bytes()), &allowed)
                .await?;
        }
        let owner: (String, i32) = sqlx::query_as(
            "SELECT block_hash,token_decimals FROM transfers WHERE deploy_id='immediate'",
        )
        .fetch_one(pool)
        .await?;
        ensure!(owner == ("i2".into(), 18));
        let after: String = sqlx::query_scalar(unchanged).fetch_one(pool).await?;
        ensure!(
            after == before,
            "repair changed existing lifecycle, transfers, or genesis rows"
        );
        ensure!(store.cursor().await? == Some(3));
    }
    let aliases = aliased_calls(pool).await?;
    ensure!(
        aliases.as_slice() == expected,
        "repeated merge repair must keep the same single alias: {aliases:?}"
    );
    let bad = report("c", "later", vec![response(false)]);
    ensure!(
        repair
            .repair_block(&complete, Some(bad), &allowed)
            .await
            .is_err()
    );
    let original: String =
        sqlx::query_scalar("SELECT amount_dust::text FROM transfers WHERE deploy_id='later'")
            .fetch_one(pool)
            .await?;
    ensure!(original == MAX_UINT);
    let legacy = block("legacy", 1, &["root"], vec![deploy("old")]);
    store
        .clone()
        .with_transfer_extraction(false)
        .index_block(&legacy, None, &allowed)
        .await?;
    repair
        .repair_block(
            &legacy,
            Some(report("legacy", "old", vec![call(), response(true)])),
            &allowed,
        )
        .await?;
    let decimals: i32 =
        sqlx::query_scalar("SELECT token_decimals FROM transfers WHERE deploy_id='old'")
            .fetch_one(pool)
            .await?;
    ensure!(decimals == 18);
    check_repair_projection(pool, &store, &repair).await?;
    check_unverified_transfers(pool, &store, PK, ADDR).await?;
    check_wallet_transfers(pool, store.with_profile(Profile::CaCanary)).await?;
    Ok(())
}

async fn check_wallet_transfers(pool: &PgPool, store: Store) -> Result<()> {
    let allowed = HashSet::new();
    let first = block("wallet", 1, &["root"], vec![deploy("wallet-start")]);
    let second = block("answer", 2, &["wallet"], vec![deploy("wallet-end")]);
    let calls = report("wallet", "wallet-start", vec![wallet_call()]);
    let result = report("answer", "wallet-end", vec![response(true)]);
    ensure!(store.index_block(&first, None, &allowed).await.is_err());
    // Both native contracts return a tuple. Wallet replies must also match
    // the payload for their success flag, including in a later block.
    for events in [
        vec![call(), bare_nil()],
        vec![wallet_call(), bare_nil()],
        vec![wallet_call(), response(false)],
        vec![
            wallet_call(),
            result_tuple(true, expr("GString", json!("bad"))),
        ],
    ] {
        let bad = report("wallet", "wallet-start", events);
        let error = store
            .index_block(&first, Some(bad), &allowed)
            .await
            .unwrap_err();
        ensure!(
            error
                .to_string()
                .contains("malformed native transfer result")
        );
    }
    ensure!(
        store
            .index_block(&first, Some(calls.clone()), &allowed)
            .await?
            .transfers
            == 0
    );
    let bad = report("answer", "wallet-end", vec![bare_nil()]);
    ensure!(
        store
            .index_block(&second, Some(bad), &allowed)
            .await
            .is_err()
    );
    ensure!(
        store
            .index_block(&second, Some(result.clone()), &allowed)
            .await?
            .transfers
            == 1
    );
    store.repair_block(&first, Some(calls), &allowed).await?;
    store.repair_block(&second, Some(result), &allowed).await?;
    let rows: Vec<(String,String,String)> = sqlx::query_as(
        "SELECT from_address,to_address,amount_dust::text FROM transfers WHERE deploy_id IN ('wallet-start','wallet-end') AND status='success'"
    ).fetch_all(pool).await?;
    let slot = "wallet:a43312cddfa714a0f1d9288c573ecccf75772d0bc558dffbe65acc77bd44547e";
    ensure!(
        rows == [(ADDR.to_owned(), slot.to_owned(), MAX_UINT.to_owned())],
        "unexpected wallet history: {rows:?}"
    );
    let immediate = block("immediate", 3, &["answer"], vec![deploy("wallet-now")]);
    let both = report(
        "immediate",
        "wallet-now",
        vec![wallet_call(), response(true)],
    );
    ensure!(
        store
            .index_block(&immediate, Some(both.clone()), &allowed)
            .await?
            .transfers
            == 1
    );
    store.repair_block(&immediate, Some(both), &allowed).await?;

    let rejected = block("refused", 4, &["immediate"], vec![deploy("wallet-refused")]);
    let denied = report("refused", "wallet-refused", vec![wallet_call(), refusal()]);
    ensure!(
        store
            .index_block(&rejected, Some(denied.clone()), &allowed)
            .await?
            .transfers
            == 0
    );
    store
        .repair_block(&rejected, Some(denied), &allowed)
        .await?;
    let refused: bool = sqlx::query_scalar(
        "SELECT NOT r.success AND NOT EXISTS(SELECT FROM transfers t WHERE t.deploy_id=r.deploy_id)
         FROM native_transfer_results r WHERE r.deploy_id='wallet-refused'",
    )
    .fetch_one(pool)
    .await?;
    ensure!(refused);
    check_wallet_refusals(pool, &store).await
}

async fn check_wallet_refusals(pool: &PgPool, store: &Store) -> Result<()> {
    let allowed = HashSet::new();
    let mut invalid_args = wallet_call();
    invalid_args["Comm"]["produces"][0]["data"]["pars"][1] = expr("GString", json!("bad args"));
    let mut invalid_amount = wallet_call();
    invalid_amount["Comm"]["produces"][0]["data"]["pars"][1]["exprs"][0]["expr_instance"]["ETupleBody"]
        ["ps"][2] = expr("GString", json!("bad amount"));
    for (id, call) in [("not-tuple", invalid_args), ("not-amount", invalid_amount)] {
        let start = block(id, 5, &["refused"], vec![deploy(id)]);
        let invalid = report(id, id, vec![call.clone(), response(true)]);
        ensure!(
            store
                .index_block(&start, Some(invalid), &allowed)
                .await
                .is_err()
        );
        let request = report(id, id, vec![call]);
        ensure!(
            store
                .index_block(&start, Some(request.clone()), &allowed)
                .await?
                .transfers
                == 0
        );
        let end = format!("{id}-reply");
        let later = block(&end, 6, &[id], vec![deploy(&end)]);
        let forged = report(&end, &end, vec![response(true)]);
        ensure!(
            store
                .index_block(&later, Some(forged), &allowed)
                .await
                .is_err()
        );
        let rejected = report(&end, &end, vec![refusal()]);
        ensure!(
            store
                .index_block(&later, Some(rejected.clone()), &allowed)
                .await?
                .transfers
                == 0
        );
        store.repair_block(&start, Some(request), &allowed).await?;
        store.repair_block(&later, Some(rejected), &allowed).await?;
        let valid: bool = sqlx::query_scalar(
            "SELECT c.requested_amount='' AND NOT r.success AND
                NOT EXISTS(SELECT FROM transfers t WHERE t.deploy_id IN (r.deploy_id,c.deploy_id))
             FROM native_transfer_calls c JOIN native_transfer_results r ON r.call_id=c.id
             WHERE c.deploy_id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        ensure!(valid);
    }
    Ok(())
}

async fn check_unverified_transfers(
    pool: &PgPool,
    store: &Store,
    pk: &str,
    from: &str,
) -> Result<()> {
    let to = asi_address(&"02".repeat(64));
    let term =
        super::intents::template(super::intents::CLIENT, from, &to, "100000000000000000000n");
    let body = block(
        "intents",
        4,
        &["root"],
        vec![
            json!({"sig":"uit-errored","deployer":pk,"term":term,"errored":true}),
            json!({"sig":"uit-invalid","deployer":pk,"term":format!("{term} | Nil")}),
            json!({"sig":"uit-valid","deployer":pk,"term":term}),
        ],
    );
    let outcome = store
        .clone()
        .with_transfer_extraction(false)
        .index_block(&body, None, &HashSet::new())
        .await?;
    ensure!(outcome.transfers == 1, "fallback transfer count");
    let scaled = format!("100.000000000000000000{}", "0".repeat(77 - 18));
    let row: (String, String, String, String, String, i32, i64) = sqlx::query_as(
        "SELECT status,from_address,to_address,amount_dust::text,amount_asi::text,
                token_decimals,timestamp
         FROM transfers WHERE deploy_id='uit-valid'",
    )
    .fetch_one(pool)
    .await?;
    ensure!(
        row.0 == "unverified"
            && row.1 == from
            && row.2 == to
            && row.3 == "100000000000000000000"
            && row.4 == scaled
            && row.5 == 18
            && row.6 == 1004,
        "unexpected fallback transfer row: {row:?}"
    );
    let matches_block_time: bool = sqlx::query_scalar(
        "SELECT created_at = (to_timestamp(timestamp::double precision / 1000.0) AT TIME ZONE 'UTC')
         FROM transfers WHERE deploy_id='uit-valid'",
    )
    .fetch_one(pool)
    .await?;
    ensure!(
        matches_block_time,
        "fallback created_at must use block time"
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM transfers WHERE block_hash='intents'")
            .fetch_one(pool)
            .await?;
    ensure!(
        count == 1,
        "errored and malformed terms must not create rows"
    );

    let sdk_term = super::intents::template(super::intents::SDK, from, &to, "42");
    let confirmed = block(
        "confirmed",
        5,
        &["root"],
        vec![json!({"sig":"uit-confirmed","deployer":pk,"term":sdk_term})],
    );
    let wire = report("confirmed", "uit-confirmed", vec![call(), response(true)]);
    let outcome = store
        .index_block(&confirmed, Some(wire), &HashSet::new())
        .await?;
    ensure!(outcome.transfers == 1);
    let confirmed: Vec<String> =
        sqlx::query_scalar("SELECT status FROM transfers WHERE deploy_id='uit-confirmed'")
            .fetch_all(pool)
            .await?;
    ensure!(
        confirmed == ["success"],
        "replay extraction must not store an unverified fallback"
    );

    sqlx::query("DELETE FROM transfers WHERE deploy_id='uit-valid'")
        .execute(pool)
        .await?;
    sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
        .execute(pool)
        .await?;
    let bucket_count = |ts: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT transfers_count FROM network_metrics_buckets
                 WHERE bucket_start <= to_timestamp($1::double precision / 1000.0)
                   AND bucket_end > to_timestamp($1::double precision / 1000.0)",
            )
            .bind(ts)
            .fetch_one(&pool)
            .await
        }
    };
    let before_backfill = bucket_count(1004).await?;
    sqlx::query("DELETE FROM indexer_state WHERE key='transfer_unverified_from'")
        .execute(pool)
        .await?;
    ensure!(
        store.backfill_transfer_intents().await? == 1,
        "backfill should restore the missing source-derived transfer"
    );
    let after_backfill = bucket_count(1004).await?;
    ensure!(crate::replay::status(pool).await?["unverified_from"] == 4);
    ensure!(
        after_backfill == before_backfill + 1,
        "backfill must reconcile existing metric buckets: before={before_backfill}, after={after_backfill}"
    );
    sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
        .execute(pool)
        .await?;
    ensure!(
        bucket_count(1004).await? == after_backfill,
        "incremental refresh must preserve reconciled bucket counts"
    );
    let backfilled: (String, String, String) = sqlx::query_as(
        "SELECT status,amount_dust::text,amount_asi::text FROM transfers WHERE deploy_id='uit-valid'",
    )
    .fetch_one(pool)
    .await?;
    ensure!(
        backfilled == ("unverified".into(), "100000000000000000000".into(), scaled),
        "unexpected backfilled row: {backfilled:?}"
    );
    ensure!(
        store.backfill_transfer_intents().await? == 0,
        "backfill must be idempotent"
    );

    let repair = Store::new(pool.clone(), 8, 0, Arc::default());
    let replay_term = super::intents::template(super::intents::SDK, from, &to, "42");
    let replay = block(
        "replayed",
        6,
        &["root"],
        vec![json!({"sig":"uit-replayed","deployer":pk,"term":replay_term})],
    );
    store
        .clone()
        .with_transfer_extraction(false)
        .index_block(&replay, None, &HashSet::new())
        .await?;
    let replay_wire = report("replayed", "uit-replayed", vec![call(), response(true)]);
    repair
        .repair_block(&replay, Some(replay_wire), &HashSet::new())
        .await?;
    let replayed_status: Vec<String> =
        sqlx::query_scalar("SELECT status FROM transfers WHERE deploy_id='uit-replayed'")
            .fetch_all(pool)
            .await?;
    ensure!(
        replayed_status == ["success"],
        "repair must replace an unverified row with a confirmed transfer"
    );

    let rejected_term = super::intents::template(super::intents::SDK, from, &to, "43");
    let rejected = block(
        "rejected",
        7,
        &["root"],
        vec![json!({"sig":"uit-rejected","deployer":pk,"term":rejected_term})],
    );
    store
        .clone()
        .with_transfer_extraction(false)
        .index_block(&rejected, None, &HashSet::new())
        .await?;
    let rejected_wire = report("rejected", "uit-rejected", vec![call(), response(false)]);
    repair
        .repair_block(&rejected, Some(rejected_wire), &HashSet::new())
        .await?;
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM transfers WHERE deploy_id='uit-rejected'")
            .fetch_one(pool)
            .await?;
    let calls: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM native_transfer_calls WHERE deploy_id='uit-rejected'",
    )
    .fetch_one(pool)
    .await?;
    ensure!(
        remaining == 0 && calls == 1,
        "a rejected replay must remove the fallback row while retaining the call observation"
    );
    Ok(())
}

async fn check_repair_projection(pool: &PgPool, store: &Store, repair: &Store) -> Result<()> {
    let allowed = HashSet::new();
    let body = block("partial", 1, &["root"], vec![deploy("partial-payment")]);
    let events = (0..3).flat_map(|_| [call(), response(true)]).collect();
    let wire = report("partial", "partial-payment", events);
    store
        .index_block(&body, Some(wire.clone()), &allowed)
        .await?;
    let projection="SELECT l.call_index,l.transfer_id,t.created_at::text FROM native_transfer_lifecycle l
        LEFT JOIN transfers t ON t.id=l.transfer_id WHERE l.completion_deploy_id='partial-payment' ORDER BY l.call_index";
    let before: Vec<(i32, i64, String)> = sqlx::query_as(projection).fetch_all(pool).await?;
    ensure!(before.len() == 3);
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM transfers WHERE id=$1")
        .bind(before[2].1)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE transfers SET event_index=NULL,to_address='stale' WHERE deploy_id='partial-payment'").execute(&mut *tx).await?;
    sqlx::query("UPDATE transfers SET event_index=CASE WHEN id=$1 THEN 1 ELSE 0 END WHERE deploy_id='partial-payment'")
        .bind(before[0].1).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO transfers(deploy_id,block_hash,block_number,event_index,from_address,to_address,amount_dust,amount_asi,timestamp)
        VALUES('partial-payment','partial',1,2,'stale','stale',1,1,1)").execute(&mut *tx).await?;
    tx.commit().await?;
    let missing: Option<i64> = sqlx::query_scalar(
        "SELECT transfer_id FROM native_transfer_lifecycle
        WHERE completion_deploy_id='partial-payment' AND call_index=2",
    )
    .fetch_one(pool)
    .await?;
    ensure!(missing.is_none());
    repair
        .repair_block(&body, Some(wire.clone()), &allowed)
        .await?;
    let after: Vec<(i32, i64, String)> = sqlx::query_as(projection).fetch_all(pool).await?;
    ensure!(
        after.len() == 3 && after[..2] == before[..2] && after[2].1 != before[2].1,
        "repair must retain existing public transfer IDs and creation timestamps"
    );
    let corrected: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM native_transfer_lifecycle l
        JOIN transfers t ON t.id=l.transfer_id WHERE l.completion_deploy_id='partial-payment'
        AND l.call_index=t.event_index AND t.to_address='target'",
    )
    .fetch_one(pool)
    .await?;
    ensure!(corrected == 3);
    let obsolete:i64=sqlx::query_scalar("SELECT count(*) FROM transfers WHERE deploy_id='partial-payment' AND native_result_id IS NULL").fetch_one(pool).await?;
    ensure!(obsolete == 0);
    repair.repair_block(&body, Some(wire), &allowed).await?;
    let repeated: Vec<(i32, i64, String)> = sqlx::query_as(projection).fetch_all(pool).await?;
    ensure!(
        repeated == after,
        "repeat repair must preserve newly restored transfers too"
    );
    Ok(())
}

async fn compare_python(pool: &PgPool, fixture: &Value) -> Result<()> {
    let store = Store::new(pool.clone(), 18, 0, Arc::default());
    let allowed = HashSet::new();
    let steps = items(fixture, "steps")?;
    for step in steps {
        let body = required(step, "wire")?.as_bytes();
        let result = store
            .index_block(&step["block"], Some(body.to_vec()), &allowed)
            .await;
        ensure!(
            result.is_ok()
                == step["accepted"]
                    .as_bool()
                    .context("missing Python outcome")?,
            "different acceptance for {}: Python {}, Rust {result:?}",
            step["block"]["blockInfo"]["blockHash"],
            step["error"]
        );
    }
    let tables = [
        "blocks",
        "block_heights",
        "block_parents",
        "deployments",
        "native_transfer_calls",
        "native_transfer_results",
        "native_transfer_result_aliases",
        "transfers",
        "balance_states",
        "block_validators",
        "validator_bonds",
        "validators",
    ];
    let mut total = 0;
    for table in tables {
        let expected = &fixture["tables"][table];
        let skip = items(expected, "skip")?
            .iter()
            .map(|v| v.as_str().context("invalid column"))
            .collect::<Result<Vec<_>>>()?;
        let sql = format!(
            "SELECT (to_jsonb(t)-$1::text[])::text AS row FROM {table} t ORDER BY (to_jsonb(t)-$1::text[])::text COLLATE \"C\""
        );
        let rows: Vec<String> = sqlx::query_scalar(&sql).bind(skip).fetch_all(pool).await?;
        let wanted = items(expected, "rows")?;
        ensure!(
            rows.len() == wanted.len(),
            "{table} count: Rust {}, Python {}",
            rows.len(),
            wanted.len()
        );
        for (actual, expected) in rows.iter().zip(wanted) {
            ensure!(
                Some(actual.as_str()) == expected.as_str(),
                "{table} drift: Rust {actual}, Python {expected}"
            );
        }
        total += rows.len();
    }
    println!(
        "Matched {} block outcomes and {total} rows across {} tables",
        steps.len(),
        tables.len()
    );
    Ok(())
}
