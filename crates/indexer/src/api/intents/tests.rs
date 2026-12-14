use super::*;
use crate::storage::{Store, asi_address};

#[test]
fn standard_calls_only() {
    let from = asi_address(&"01".repeat(64));
    let to = asi_address(&"02".repeat(64));
    let big = "100000000000000000000n";
    for pattern in [CLIENT, SDK] {
        let term = template(pattern, &from, &to, big);
        assert_eq!(
            parse(&term, &from, 18),
            Some((
                to.as_str(),
                "100000000000000000000",
                "100.000000000000000000".into()
            ))
        );
        assert_eq!(
            parse(&term.replace(big, "1"), &from, 8),
            Some((to.as_str(), "1", "0.00000001".into()))
        );
        assert!(parse(&term, &to, 18).is_none());
        for invalid in [
            format!("/* {term} */"),
            format!("if (false) {{ {term} }}"),
            format!("{term} | {term}"),
            term.replacen(&to, &from, 1),
            term.replace(&to, &"1".repeat(50)),
            term.replace(big, "0"),
            term.replace(big, "100000000000000000000"),
            term.replace(big, &format!("{}n", "9".repeat(78))),
            term.replace(big, "amount"),
        ] {
            assert!(parse(&invalid, &from, 18).is_none());
        }
    }
    let sdk = template(SDK, &from, &to, "42");
    assert!(parse(&sdk.replacen(" 42,", " 43,", 1), &from, 18).is_none());
}

pub(crate) async fn check_intents(
    pool: &PgPool,
    store: &Store,
    pk: &str,
    from: &str,
) -> anyhow::Result<()> {
    let to = asi_address(&"02".repeat(64));
    let term = template(CLIENT, from, &to, "100000000000000000000n");
    let body = json!({
        "blockInfo":{"blockHash":"intents","blockNumber":4,"timestamp":7,
            "sender":"validator","parentsHashList":["root"],"isFinalized":true},
        "deploys":[
            {"sig":"cit","deployer":pk,"term":term,"errored":true},
            {"sig":"bit","deployer":pk,"term":format!("{term} | Nil")},
            {"sig":"ait","deployer":pk,"term":term}
        ]
    });
    let outcome = store
        .clone()
        .with_transfer_extraction(false)
        .index_block(&body, None, &Default::default())
        .await?;
    assert_eq!(outcome.transfers, 0);
    let params = |before| Params {
        before,
        limit: Some(1),
    };
    let first = load(pool, params(None)).await.unwrap();
    assert_eq!(first, json!({"intents":[], "next_cursor":"4:bit"}));
    let second = load(pool, params(Some("4:bit".into()))).await.unwrap();
    assert_eq!(
        second,
        json!({"intents":[{
        "deploy_id":"ait","block_number":4,"block_hash":"intents","timestamp":7,
        "block_finalization_status":"finalized","verification":"unverified",
        "from_address":from,"to_address":to,"requested_amount_dust":"100000000000000000000",
        "requested_amount_asi":"100.000000000000000000","token_decimals":18
    }],"next_cursor":null})
    );

    // Replay evidence belongs to the initiating deploy. Even a call without
    // a local successful transfer must take precedence over a source hint.
    sqlx::query("INSERT INTO native_transfer_calls
        (id,block_hash,deploy_id,event_index,return_channel,requested_amount,token_decimals,timestamp)
        VALUES ('intent-call','intents','ait',0,'reply','100000000000000000000',18,7)")
        .execute(pool).await?;
    assert_eq!(
        load(pool, Params::default()).await.unwrap()["intents"],
        json!([])
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM transfers WHERE block_hash='intents'")
            .fetch_one(pool)
            .await?;
    assert_eq!(count, 0);
    Ok(())
}
