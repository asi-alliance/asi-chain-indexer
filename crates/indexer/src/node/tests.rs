use super::*;
use axum::{Json, Router, http::StatusCode, routing::get};
use prost::Message;
use prost_reflect::DynamicMessage;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::net::TcpListener;

const MAX: &str = "115792089237316195423570985008687907853269984665640564039457584007913129639935";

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
    let profile = Profile::Uint256;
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
    let short = message(
        profile,
        "casper.DeployDataProto",
        &[("phloPrice", Wire::Bytes(vec![0; 31].into()))],
    );
    assert!(profile.normalize(short).is_err());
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
    for profile in [Profile::Classic, Profile::Uint256] {
        for (name, field, numbers, binary) in [
            ("casper.Status", "minPhloPrice", [7, 18], false),
            ("casper.DeployInfo", "phloPrice", [7, 16], false),
            ("casper.DeployDataProto", "phloPrice", [7, 15], true),
            ("casper.BondInfo", "stake", [2, 3], false),
            ("casper.BondProto", "stake", [2, 3], true),
            ("casper.TransferInfo", "amountRaw", [3, 6], false),
        ] {
            let amount = match (name, profile, binary) {
                ("casper.TransferInfo", _, _) => Wire::String("1".into()),
                (_, Profile::Classic, _) => Wire::I64(1),
                (_, Profile::Uint256, true) => Wire::Bytes(vec![1; 32].into()),
                (_, Profile::Uint256, false) => Wire::String("1".into()),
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
        NodeClient::new("127.0.0.1", port, port, "classic", timeout, 1024 * 1024).unwrap(),
        task,
    )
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
