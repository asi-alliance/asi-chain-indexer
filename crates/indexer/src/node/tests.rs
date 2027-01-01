use super::*;
use axum::{Json, Router, http::StatusCode, routing::get};
use prost::Message;
use prost_reflect::DynamicMessage;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::net::TcpListener;

const MAX: &str = "115792089237316195423570985008687907853269984665640564039457584007913129639935";

#[test]
fn native_balance_requires_a_successful_reply_at_the_finalized_block() -> Result<()> {
    let hash = "ab".repeat(32);
    let reply = |amount: Value| {
        json!({
            "block":{"blockHash":hash,"blockNumber":7},
            "expr":[{"ExprTuple":{"data":[{"ExprBool":{"data":true}},amount]}}]
        })
    };
    let mut data = reply(json!({"ExprBigInt":{"data":MAX}}));
    assert_eq!(wallet_balance(&data, &hash, 7)?, MAX);
    assert!(wallet_balance(&data, &"cc".repeat(32), 7).is_err());
    assert!(wallet_balance(&data, &hash, 8).is_err());
    data["expr"][0]["ExprTuple"]["data"][0]["ExprBool"]["data"] = json!(false);
    assert!(wallet_balance(&data, &hash, 7).is_err());
    let mut zero = reply(json!({"ExprInt":{"data":0}}));
    zero["block"] = json!({"blockInfo":zero["block"]});
    assert_eq!(wallet_balance(&zero, &hash, 7)?, "0");
    for bad in [
        json!({"ExprBigInt":{"data":format!("{MAX}0")}}),
        json!({"ExprInt":{"data":-1}}),
        json!({"ExprString":{"data":"refused"}}),
        json!({"ExprInt":{"data":1},"ExprBigInt":{"data":"2"}}),
    ] {
        assert!(wallet_balance(&reply(bad), &hash, 7).is_err());
    }
    let mut multiple = reply(json!({"ExprInt":{"data":"1"}}));
    multiple["expr"] = json!([multiple["expr"][0], multiple["expr"][0]]);
    assert!(wallet_balance(&multiple, &hash, 7).is_err());
    Ok(())
}

fn message(profile: Profile, name: &str, fields: &[(&str, Wire)]) -> DynamicMessage {
    let desc = profile.pool().get_message_by_name(name).unwrap();
    let mut m = DynamicMessage::new(desc);
    for (field, value) in fields {
        m.try_set_field_by_name(field, value.clone()).unwrap();
    }
    m
}

#[test]
fn nested_monetary_fields_with_the_opposite_profile_fail_the_whole_block() {
    for (source, target, stake) in [
        (Profile::Uint256, Profile::Classic, Wire::String(MAX.into())),
        (Profile::Classic, Profile::Uint256, Wire::I64(10)),
    ] {
        let bond = message(source, "casper.BondInfo", &[("stake", stake)]);
        let block = message(
            source,
            "casper.LightBlockInfo",
            &[("bonds", Wire::List(vec![Wire::Message(bond)]))],
        );
        let encoded = block.encode_to_vec();
        let decoded = DynamicMessage::decode(
            target
                .pool()
                .get_message_by_name("casper.LightBlockInfo")
                .unwrap(),
            encoded.as_slice(),
        )
        .unwrap();
        assert!(target.normalize(decoded).is_err());
    }
}

#[test]
fn exact_uint256_text_and_bytes_use_json_integer_tokens() {
    for profile in [Profile::Uint256, Profile::CaCanary] {
        for (name, field, value) in [
            ("casper.Status", "minPhloPrice", Wire::String(MAX.into())),
            ("casper.DeployInfo", "phloPrice", Wire::String(MAX.into())),
            (
                "casper.DeployDataProto",
                "phloPrice",
                Wire::Bytes(vec![255; 32].into()),
            ),
            ("casper.BondInfo", "stake", Wire::String(MAX.into())),
            (
                "casper.BondProto",
                "stake",
                Wire::Bytes(vec![255; 32].into()),
            ),
        ] {
            let decoded = profile
                .normalize(message(profile, name, &[(field, value)]))
                .unwrap();
            assert!(decoded[field].is_number());
            assert_eq!(decoded[field].to_string(), MAX);
        }
        let short = message(
            profile,
            "casper.DeployDataProto",
            &[("phloPrice", Wire::Bytes(vec![0; 31].into()))],
        );
        assert!(profile.normalize(short).is_err());
    }
    for bad in [
        "",
        "-2",
        "01",
        "1e4",
        "1.5",
        &format!("{MAX}0"),
        "115792089237316195423570985008687907853269984665640564039457584007913129639936",
    ] {
        assert!(amount_number(bad).is_err());
    }
}

#[test]
fn malformed_wire_or_absent_oneof_does_not_create_default_success() {
    let desc = Profile::Classic
        .pool()
        .get_message_by_name("casper.BondInfo")
        .unwrap();
    // Field 2 is classic stake, but this message supplies length-delimited data.
    let wrong = DynamicMessage::decode(desc, &[0x12, 1, 1][..]);
    assert!(wrong.is_err() || Profile::Classic.normalize(wrong.unwrap()).is_err());
    let empty = message(Profile::Classic, "casper.v1.BlockResponse", &[]);
    assert!(payload(empty, "blockInfo").is_err());
    let mut negative = message(
        Profile::Classic,
        "casper.v1.IsFinalizedResponse",
        &[("isFinalized", Wire::Bool(false))],
    );
    assert_eq!(
        take_value(&mut negative, "isFinalized").unwrap(),
        Wire::Bool(false)
    );
}

#[test]
fn malformed_monetary_tags_are_rejected_even_alongside_valid_values() {
    use prost::encoding::{WireType, encode_key};
    for profile in [
        Profile::Classic,
        Profile::Uint256,
        Profile::CostAccountedRho,
        Profile::CaCanary,
    ] {
        for (name, field, numbers, binary) in [
            ("casper.Status", "minPhloPrice", [7, 18], false),
            ("casper.DeployInfo", "phloPrice", [7, 16], false),
            ("casper.DeployDataProto", "phloPrice", [7, 15], true),
            ("casper.BondInfo", "stake", [2, 3], false),
            ("casper.BondProto", "stake", [2, 3], true),
            ("casper.TransferInfo", "amountRaw", [3, 6], false),
        ] {
            let (field, amount) =
                if name == "casper.TransferInfo" && profile == Profile::CostAccountedRho {
                    ("amount", Wire::I64(1))
                } else {
                    (
                        field,
                        match (name, profile, binary) {
                            ("casper.TransferInfo", _, _) => Wire::String("1".into()),
                            (_, Profile::Classic | Profile::CostAccountedRho, _) => Wire::I64(1),
                            (_, _, true) => Wire::Bytes(vec![1; 32].into()),
                            (_, _, false) => Wire::String("1".into()),
                        },
                    )
                };
            let valid = message(profile, name, &[(field, amount)]).encode_to_vec();
            let desc = profile.pool().get_message_by_name(name).unwrap();
            for tag in numbers {
                let mut bytes = valid.clone();
                // Neither a classic nor a uint256 monetary field uses fixed32.
                encode_key(tag, WireType::ThirtyTwoBit, &mut bytes);
                bytes.extend_from_slice(&[0; 4]);
                let result = DynamicMessage::decode(desc.clone(), bytes.as_slice())
                    .map_err(anyhow::Error::from)
                    .and_then(|m| profile.normalize(m));
                assert!(
                    result.is_err(),
                    "accepted unexpected monetary wire field {name}/{tag}"
                );
            }
            // Future additions on unrelated tags remain compatible.
            let mut extended = valid;
            encode_key(300, WireType::ThirtyTwoBit, &mut extended);
            extended.extend_from_slice(&[0; 4]);
            assert!(
                profile
                    .normalize(DynamicMessage::decode(desc, extended.as_slice()).unwrap())
                    .is_ok()
            );
        }
    }
}

#[test]
fn ambiguous_transfer_amounts_stay_unknown_and_signed_attempts_survive() {
    for (profile, fields, expected) in [
        (Profile::Classic, vec![("amount", Wire::I64(7))], json!("7")),
        (
            Profile::CostAccountedRho,
            vec![("amount", Wire::I64(i64::MAX))],
            json!(i64::MAX.to_string()),
        ),
        (
            Profile::CostAccountedRho,
            vec![("amount", Wire::I64(-1))],
            Value::Null,
        ),
        (
            Profile::CaCanary,
            vec![("amountRaw", Wire::String(MAX.into()))],
            json!(MAX),
        ),
        (
            Profile::Classic,
            vec![("amount", Wire::I64(-1))],
            Value::Null,
        ),
        (Profile::Uint256, vec![], Value::Null),
        (
            Profile::Uint256,
            vec![("amountRaw", Wire::String(format!("-{MAX}0")))],
            json!(format!("-{MAX}0")),
        ),
        (
            Profile::Classic,
            vec![
                ("amount", Wire::I64(12)),
                ("amountRaw", Wire::String("012".into())),
            ],
            Value::Null,
        ),
    ] {
        let normalized = profile
            .normalize(message(profile, "casper.TransferInfo", &fields))
            .unwrap();
        assert_eq!(normalized["amountRaw"], expected)
    }
}

#[test]
fn missing_entries_preserve_negative_floor_but_require_height_and_hash() {
    let sample = |hash: Vec<u8>, height| {
        message(
            Profile::Classic,
            "casper.v1.BlockUnavailableInfo",
            &[
                ("hash", Wire::Bytes(hash.into())),
                ("block_height", Wire::I64(height)),
                ("prune_floor", Wire::I64(-1)),
            ],
        )
    };
    assert_eq!(
        rpc::missing(sample(vec![0, 255], 10)).unwrap(),
        MissingBlock {
            block_hash: "00ff".into(),
            block_height: 10,
            prune_floor: -1
        }
    );
    assert!(rpc::missing(sample(vec![], 10)).is_err());
    assert!(rpc::missing(sample(vec![1], -1)).is_err());
}

#[test]
fn cost_profiles_have_distinct_wire_tags_and_finite_recursive_signatures() {
    let profile = Profile::CostAccountedRho;
    for (name, tag) in [
        ("classic", 14),
        ("uint256", 14),
        ("cost-accounted-rho", 22),
        ("ca-canary", 14),
    ] {
        let selected = name.parse::<Profile>().unwrap();
        assert_eq!(selected.to_string(), name);
        let desc = selected
            .pool()
            .get_message_by_name("casper.DeployDataProto")
            .unwrap();
        assert_eq!(desc.get_field_by_name("parameters").unwrap().number(), tag);
        assert_eq!(
            desc.get_field_by_name("cosigners").map(|f| f.number()),
            (selected == profile).then_some(14)
        );
    }
    assert!("ca".parse::<Profile>().is_err());
    let leaf = message(profile, "casper.SigCompound", &[]);
    let nested = message(
        profile,
        "casper.SigCompound",
        &[("whynot", Wire::Message(leaf))],
    );
    let result = profile.normalize(nested).unwrap();
    assert!(result["tensor"].is_null());
    assert!(
        result["whynot"]
            .as_object()
            .unwrap()
            .values()
            .all(Value::is_null)
    );
}

#[test]
fn pending_identity_depends_on_offer_and_policy() {
    for profile in [Profile::CostAccountedRho, Profile::CaCanary] {
        let nested = |name, fields: &[(&str, Wire)]| Wire::Message(message(profile, name, fields));
        let pending = |deploy: DynamicMessage| {
            let row = nested(
                "casper.PendingDeployInfo",
                &[
                    ("deploy", Wire::Message(deploy)),
                    ("isRejected", Wire::Bool(true)),
                ],
            );
            let data = message(
                profile,
                "casper.PendingDeploysResponsePayload",
                &[
                    ("deploys", Wire::List(vec![row])),
                    ("totalAvailable", Wire::U32(3)),
                ],
            );
            let wire = data.encode_to_vec();
            let decoded = DynamicMessage::decode(
                profile
                    .pool()
                    .get_message_by_name("casper.PendingDeploysResponsePayload")
                    .unwrap(),
                wire.as_slice(),
            )
            .unwrap();
            let mut payload = profile.normalize(decoded).unwrap();
            normalize_pending(profile, &mut payload).unwrap();
            let snapshot = crate::pending::Snapshot::new(payload, None).unwrap();
            let mut poll = crate::pending::merge(&mut [None], vec![Ok(snapshot)], false);
            assert_eq!(poll.total_available, 3);
            assert_eq!(poll.rows[0]["isRejected"], true);
            poll.rows.remove(0)
        };
        let price = if profile == Profile::CaCanary {
            Wire::Bytes(vec![255; 32].into())
        } else {
            Wire::I64(1)
        };
        let mut deploy = message(
            profile,
            "casper.DeployDataProto",
            &[
                ("sig", Wire::Bytes(vec![0xab].into())),
                ("deployer", Wire::Bytes(vec![0xcd].into())),
                ("phloPrice", price),
            ],
        );
        let ordinary = pending(deploy.clone());
        assert_eq!(ordinary["sig"], "ab");
        assert_eq!(ordinary["deployer"], "cd");
        if profile == Profile::CaCanary {
            assert_eq!(ordinary["phloPrice"].to_string(), MAX);
            continue;
        }
        deploy.set_field_by_name("deployId", Wire::Bytes(vec![0x01, 0xef].into()));
        assert_eq!(pending(deploy.clone())["deployer"], "");
        for (policy, name, expected) in [
            ("allOf", "casper.AllOfPolicyV61", "05"),
            ("threshold", "casper.ThresholdPolicyV61", ""),
        ] {
            let member = |key| {
                nested(
                    "casper.PrincipalV61",
                    &[("publicKey", Wire::Bytes(vec![key].into()))],
                )
            };
            let group = nested(name, &[("members", Wire::List(vec![member(5), member(6)]))]);
            let policy = nested("casper.AuthorizationPolicyV61", &[(policy, group)]);
            deploy.set_field_by_name(
                "authorizationV61",
                nested("casper.DeployAuthorizationV61", &[("policy", policy)]),
            );
            let offered = pending(deploy.clone());
            assert_eq!(offered["sig"], "01ef");
            assert_eq!(offered["deployer"], expected);
        }
    }
}

async fn http_mock(router: Router) -> (NodeClient, tokio::task::JoinHandle<()>) {
    http_mock_with_timeout(router, Duration::from_secs(2)).await
}

async fn http_mock_with_timeout(
    router: Router,
    timeout: Duration,
) -> (NodeClient, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (
        NodeClient::new(
            "127.0.0.1",
            port,
            port,
            Profile::Classic,
            timeout,
            1024 * 1024,
        )
        .unwrap(),
        task,
    )
}

#[tokio::test]
async fn canary_reads_exact_active_stakes_in_one_exploration() {
    let snapshot = |keys: &[&str], stake: Value| {
        let active = keys
            .iter()
            .map(|k| json!({"ExprBytes":{"data":k}}))
            .collect::<Vec<_>>();
        json!({"expr":[{"ExprTuple":{"data":[
            {"ExprMap":{"data":{"aa":{"ExprBigInt":{"data":stake}},"bb":{"ExprBigInt":{"data":"1"}}}}},
            {"ExprSet":{"data":active}}
        ]}}]})
    };
    let reply = snapshot(&["aa"], json!(MAX));
    let router = Router::new().route(
        "/api/explore-deploy",
        axum::routing::post(move |Json(body): Json<Value>| async move {
            let term = body["term"].as_str().unwrap();
            assert!(term.contains("getBonds") && term.contains("getActiveValidators"));
            Json(reply)
        }),
    );
    let (mut client, server) = http_mock(router).await;
    client.rpc.profile = Profile::CaCanary;
    let rows = client.active_validators().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["validator"], "aa");
    assert_eq!(rows[0]["stake"].to_string(), MAX);
    server.abort();
    assert!(
        canary_validators(&snapshot(&[], json!(1)))
            .unwrap()
            .is_empty()
    );
    for invalid in [
        json!({"expr":[]}),
        snapshot(&["aa", "aa"], json!(2)),
        snapshot(&["cc"], json!(2)),
        snapshot(&["aa"], json!("01")),
        snapshot(&["aa"], json!(format!("{MAX}0"))),
    ] {
        assert!(canary_validators(&invalid).is_err());
    }
}

#[tokio::test]
async fn trace_limit_covers_declared_and_streamed_bodies_and_allows_exact_retries() {
    use axum::body::Body;
    for chunked in [false, true] {
        let router = Router::new().route(
            "/reporting/trace",
            get(move || async move {
                if chunked {
                    Body::from_stream(futures::stream::iter([
                        Ok::<_, std::io::Error>("abc"),
                        Ok("def"),
                    ]))
                } else {
                    Body::from("abcdef")
                }
            }),
        );
        let (client, server) = http_mock(router).await;
        let metrics = Arc::new(Metrics::default());
        let client = client.with_metrics(metrics.clone());
        let error = client.trace_bytes("hash", 5).await.unwrap_err();
        assert!(error.is::<ReplayTooLarge>());
        assert!(error.to_string().contains("TRACE_MAX_RESPONSE_BYTES=5"));
        assert_eq!(metrics.replay().oversized, Some(true));
        assert_eq!(metrics.replay().trace_bytes, Some(6));
        assert_eq!(client.trace_bytes("hash", 6).await.unwrap(), b"abcdef");
        assert_eq!(metrics.replay().oversized, Some(false));
        let scrape = metrics.encode().unwrap();
        assert!(scrape.contains("indexer_trace_oversized_total 1\n"));
        assert!(scrape.contains("indexer_trace_bytes_count 2\n"));
        server.abort();
    }
}

#[tokio::test]
async fn availability_probe_never_fetches_full_blocks_on_success_or_block_errors() {
    let path = format!("/api/block/{}", "f".repeat(64));
    let probe = format!("{path}/availability");
    for (status, body, expected) in [
        (200, "true", Some(Availability::Available)),
        (200, "false", None),
        (200, "{}", None),
        (200, "not json", None),
        (
            404,
            r#"{"error":"block_not_found"}"#,
            Some(Availability::Missing),
        ),
        (
            410,
            r#"{"error":"block_pruned"}"#,
            Some(Availability::Pruned),
        ),
        (
            503,
            r#"{"error":"block_unavailable"}"#,
            Some(Availability::Unavailable),
        ),
        (404, "", None),
        (404, "{}", None),
        (404, r#"{"error":"block_pruned"}"#, None),
        (429, r#"{"error":"rate_limited"}"#, None),
        (503, r#"{"error":"observer_busy"}"#, None),
        (500, r#"{"error":"endpoint_not_found"}"#, None),
    ] {
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = reads.clone();
        let router = Router::new()
            .route(
                &probe,
                get(move || async move { (StatusCode::from_u16(status).unwrap(), body) }),
            )
            .route(
                &path,
                get(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    async { Json(json!({"blockInfo": {}})) }
                }),
            );
        let (client, server) = http_mock(router).await;
        assert_eq!(
            client.block_availability(&"F".repeat(64)).await.ok(),
            expected,
            "HTTP {status} {body}"
        );
        assert_eq!(reads.load(Ordering::Relaxed), 0, "HTTP {status} {body}");
        server.abort();
    }
}

#[tokio::test]
async fn legacy_block_fallback_tracks_observer_upgrades_and_rollbacks() {
    for (status, code, expected) in [
        (200, "", Some(Availability::Available)),
        (410, "block_pruned", Some(Availability::Pruned)),
        (503, "block_unavailable", Some(Availability::Unavailable)),
        (404, "block_not_found", Some(Availability::Missing)),
        (503, "observer_busy", None),
        (404, "block_pruned", None),
        (404, "endpoint_not_found", None),
    ] {
        let upgraded = Arc::new(AtomicBool::new(false));
        let supported = upgraded.clone();
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = reads.clone();
        let router = Router::new()
            .route(
                "/api/block/{hash}/availability",
                get(move || {
                    let enabled = supported.load(Ordering::Relaxed);
                    async move {
                        if enabled {
                            (StatusCode::OK, Json(json!(true)))
                        } else {
                            (
                                StatusCode::NOT_FOUND,
                                Json(json!({"error":"endpoint_not_found"})),
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/block/{hash}",
                get(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    async move {
                        (
                            StatusCode::from_u16(status).unwrap(),
                            Json(json!({"error":code})),
                        )
                    }
                }),
            );
        let (client, server) = http_mock(router).await;
        let hash = "f".repeat(64);
        assert_eq!(client.block_availability(&hash).await.ok(), expected);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        upgraded.store(true, Ordering::Relaxed);
        assert_eq!(
            client.block_availability(&hash).await.unwrap(),
            Availability::Available
        );
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        upgraded.store(false, Ordering::Relaxed);
        assert_eq!(client.block_availability(&hash).await.ok(), expected);
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        server.abort();
    }
}

#[tokio::test]
async fn availability_probe_and_legacy_fallback_share_one_deadline() {
    // Each response fits the timeout alone. A fresh timeout for the fallback
    // would let the full block read succeed.
    const DELAY: Duration = Duration::from_millis(400);
    const TIMEOUT: Duration = Duration::from_millis(600);
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = reads.clone();
    let router = Router::new()
        .route(
            "/api/block/{hash}/availability",
            get(|| async {
                tokio::time::sleep(DELAY).await;
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error":"endpoint_not_found"})),
                )
            }),
        )
        .route(
            "/api/block/{hash}",
            get(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                async {
                    tokio::time::sleep(DELAY).await;
                    Json(json!({"blockInfo": {}}))
                }
            }),
        );
    let (client, server) = http_mock_with_timeout(router, TIMEOUT).await;
    let error = client
        .block_availability(&"f".repeat(64))
        .await
        .unwrap_err();
    assert_eq!(reads.load(Ordering::Relaxed), 1, "fallback must start");
    assert!(error.is::<tokio::time::error::Elapsed>(), "{error:#}");
    server.abort();
}

#[tokio::test]
async fn trace_gone_is_typed() {
    let router = Router::new().route("/reporting/trace", get(|| async { StatusCode::GONE }));
    let (client, server) = http_mock(router).await;
    assert!(
        client
            .trace_bytes("hash", 1024)
            .await
            .unwrap_err()
            .is::<ReplayHistoryGone>()
    );
    server.abort();
}

#[tokio::test]
async fn balance_uses_verified_precision_and_exact_snapshot_fields() {
    let block = "a".repeat(64);
    let reply = json!({"address":"example","balance":MAX,"blockHash":block,"blockNumber":i64::MAX});
    let router = Router::new().route(
        "/api/balance/{addr}",
        get(move || {
            let reply = reply.clone();
            async move { Json(reply) }
        }),
    );
    let (client, server) = http_mock(router).await;
    assert!(client.address_balance("example").await.is_err());
    client.precision.set(18).unwrap();
    assert_eq!(
        client.address_balance("example").await.unwrap(),
        json!({
        "address":"example","balance":MAX,"token_decimals":18,"block_hash":block,"block_number":i64::MAX})
    );
    assert!(client.address_balance("different").await.is_err());
    server.abort();
}
