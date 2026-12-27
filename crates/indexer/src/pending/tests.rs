use super::*;

const NOW: i64 = 1_700_000_000_000;

fn holder(evidence: Value) -> Snapshot {
    let data = json!({
        "deploys": [{
            "deploy": {"sig": "ab", "validAfterBlockNumber": 120, "term": "private"},
            "isRejected": false
        }],
        "totalAvailable": 1
    });
    let mut headers = MetadataMap::new();
    if !evidence.is_null() {
        let report = json!([{"sig": "ab", "observation": evidence}]);
        headers.insert(HEADER, report.to_string().parse().unwrap());
    }
    let mut snapshot = Snapshot::new(data, Some(&headers)).unwrap();
    snapshot.polled_at_ms = NOW;
    snapshot
}

fn proposal(height: i64) -> Snapshot {
    holder(json!({"proposal_height": height, "observed_at_ms": NOW - 1}))
}

fn pair(left: Snapshot, right: Snapshot) -> Poll {
    merge(&mut [None, None], vec![Ok(left), Ok(right)], true)
}

fn describe(poll: &Poll) -> Value {
    poll.view.describe("ab", Some(120), false, NOW)
}

#[test]
fn all_holders_must_support_the_strict_bound() {
    let poll = pair(proposal(118), proposal(120));
    assert_eq!(
        (poll.reachable, poll.total_available, poll.rows.len()),
        (2, 1, 1)
    );
    let value = describe(&poll);
    assert_eq!(value["earliest_possible_height"], 121);
    assert_eq!(value["defer_reason"], "height");
    assert_eq!(value["holders"][0]["observation"]["proposal_height"], 118);
    assert_eq!(value["holders"][1]["observation"]["proposal_height"], 120);
    assert_eq!(
        value["holders"][1]["observation"]["observed_at_ms"],
        NOW - 1
    );
    assert!(!value.to_string().contains("private"));
    let mixed = pair(proposal(118), proposal(121));
    assert_eq!(describe(&mixed)["defer_reason"], "unknown");
    // Changes to diagnostics alone must not trigger a row rewrite.
    assert_eq!(poll.rows, mixed.rows);
    let decision = holder(json!({"decision":"height_deferred", "observed_at_ms": NOW}));
    assert_eq!(
        describe(&pair(proposal(120), decision))["defer_reason"],
        "height"
    );
    assert_eq!(
        poll.view.describe("ab", Some(120), true, NOW)["defer_reason"],
        "unknown"
    );
    assert_eq!(
        poll.view.describe("ab", Some(119), false, NOW)["defer_reason"],
        "unknown"
    );
}

#[test]
fn missing_stale_or_contradictory_evidence_never_explains_a_wait() {
    for evidence in [
        Value::Null,
        json!({"proposal_height":120, "observed_at_ms":NOW-30_000}),
        json!({"proposal_height":120, "observed_at_ms":NOW+1}),
        json!({"proposal_height":120, "observed_at_ms":NOW, "decision":"selected"}),
        json!({"proposal_height":121, "observed_at_ms":NOW, "decision":"height_deferred"}),
        json!({"proposal_height":120, "observed_at_ms":NOW, "decision":"internal-host"}),
        json!({"proposal_height":-1, "observed_at_ms":NOW}),
    ] {
        let poll = pair(proposal(120), holder(evidence));
        let result = describe(&poll);
        assert_eq!(result["defer_reason"], "unknown");
        assert!(!result.to_string().contains("internal-host"));
    }
    let poll = pair(proposal(118), proposal(120));
    let expired = poll.view.describe("ab", Some(120), false, NOW + 30_000);
    assert_eq!(expired["defer_reason"], "unknown");
    assert_eq!(expired["coverage_complete"], false);
    for bound in [None, Some(-1), Some(i64::MAX)] {
        assert!(poll.view.describe("ab", bound, false, NOW)["earliest_possible_height"].is_null());
    }
}

#[test]
fn failed_or_truncated_polls_preserve_counts_without_claiming_coverage() {
    let mut slots = [None, None];
    let mut capped = proposal(118);
    capped.total = 4;
    let poll = merge(&mut slots, vec![Ok(capped), Ok(proposal(120))], true);
    assert_eq!((poll.total_available, poll.rows.len()), (4, 1));
    assert_eq!(describe(&poll)["coverage_complete"], false);
    assert_eq!(describe(&poll)["defer_reason"], "unknown");

    let failed = || Err(anyhow::anyhow!("unavailable"));
    let cached = merge(&mut slots, vec![Ok(proposal(120)), failed()], true);
    assert_eq!(cached.reachable, 1);
    assert_eq!(describe(&cached)["holders"].as_array().unwrap().len(), 2);
    assert_eq!(describe(&cached)["defer_reason"], "unknown");
    slots[1].as_mut().unwrap().received -= MAX_AGE;
    let expired = merge(&mut slots, vec![Ok(proposal(120)), failed()], true);
    assert_eq!(describe(&expired)["holders"].as_array().unwrap().len(), 1);
    assert_eq!(describe(&expired)["defer_reason"], "unknown");

    let mut empty = Snapshot::new(json!({"deploys": [], "totalAvailable": 0}), None).unwrap();
    empty.polled_at_ms = NOW - 30_000;
    let stale = pair(proposal(120), empty);
    assert_eq!(describe(&stale)["defer_reason"], "unknown");
}

#[test]
fn metadata_is_scoped_to_the_reporting_holder_and_signature() {
    let mut other = proposal(118);
    other.rows[0]["sig"] = json!("cd");
    let poll = pair(other, holder(Value::Null));
    assert_eq!(poll.rows.len(), 2);
    assert_eq!(describe(&poll)["defer_reason"], "unknown");
    assert!(describe(&poll)["holders"][0]["observation"].is_null());

    let entry = json!({"sig":"ab","observation":{"proposal_height":120,"observed_at_ms":NOW}});
    let mut headers = MetadataMap::new();
    headers.insert(HEADER, json!([entry, entry]).to_string().parse().unwrap());
    assert!(observations(&headers).is_none());
    let oversized = format!("[{}]", " ".repeat(MAX_OBSERVATION_BYTES - 1));
    headers.insert(HEADER, oversized.parse().unwrap());
    assert!(observations(&headers).is_none());
}

#[test]
fn mixed_buffers_keep_the_non_rejected_row_in_either_order() {
    let mut rejected = proposal(120);
    rejected.rows[0]["isRejected"] = json!(true);
    for poll in [
        pair(rejected.clone(), proposal(119)),
        pair(proposal(119), rejected),
    ] {
        assert_eq!(poll.rows.len(), 1);
        assert_eq!(poll.rows[0]["isRejected"], false);
        assert_eq!(describe(&poll)["defer_reason"], "unknown");
    }
}
