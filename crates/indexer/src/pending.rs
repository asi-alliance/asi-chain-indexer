//! Merge validator buffers while keeping short-lived proposal evidence out of database writes.

use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tonic::metadata::MetadataMap;

const MAX_AGE: Duration = Duration::from_secs(30);
const HEADER: &str = "x-asi-pending-observations-v1";
// Leave space for the other headers in the client's 16 KiB HTTP/2 header list.
const MAX_OBSERVATION_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    HeightDeferred,
    Selected,
    Other,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    observed_at_ms: i64,
    proposal_height: Option<i64>,
    decision: Option<Decision>,
}

impl Observation {
    fn supports_deferral(self, bound: i64) -> bool {
        match (self.proposal_height, self.decision) {
            (Some(height), None | Some(Decision::HeightDeferred)) => (0..=bound).contains(&height),
            (None, Some(Decision::HeightDeferred)) => true,
            _ => false,
        }
    }
}

// Only an explicit, per-signature observation from the same RPC can explain
// a wait. Bad or ambiguous metadata must never discard the pending snapshot.
fn observations(metadata: &MetadataMap) -> Option<HashMap<String, Observation>> {
    #[derive(Deserialize)]
    struct Entry {
        sig: String,
        observation: Observation,
    }
    let mut headers = metadata.get_all(HEADER).iter();
    let bytes = headers.next()?.as_bytes();
    if headers.next().is_some() || bytes.len() > MAX_OBSERVATION_BYTES {
        return None;
    }
    let entries: Vec<Entry> = serde_json::from_slice(bytes).ok()?;
    let mut by_sig = HashMap::new();
    for entry in entries {
        if by_sig.insert(entry.sig, entry.observation).is_some() {
            return None;
        }
    }
    Some(by_sig)
}

#[derive(Clone)]
pub struct Snapshot {
    received: Instant,
    polled_at_ms: i64,
    rows: Vec<Value>,
    total: u64,
    observations: HashMap<String, Observation>,
}

impl Snapshot {
    pub fn new(mut data: Value, metadata: Option<&MetadataMap>) -> Result<Self> {
        let Value::Array(mut rows) = data["deploys"].take() else {
            anyhow::bail!("pending deploy list missing");
        };
        for entry in &mut rows {
            let mut deploy = entry["deploy"].take();
            deploy["isRejected"] = entry["isRejected"].take();
            *entry = deploy;
        }
        Ok(Self {
            received: Instant::now(),
            polled_at_ms: Utc::now().timestamp_millis(),
            total: data["totalAvailable"].as_u64().unwrap_or(rows.len() as u64),
            rows,
            observations: metadata.and_then(observations).unwrap_or_default(),
        })
    }
}

struct Holder {
    source: usize,
    polled_at_ms: i64,
    bound: Option<i64>,
    rejected: bool,
    observation: Option<Observation>,
}

#[derive(Default)]
pub struct View {
    complete: bool,
    oldest_poll_ms: i64,
    holders: HashMap<String, Vec<Holder>>,
}

pub struct Poll {
    pub rows: Vec<Value>,
    pub reachable: usize,
    pub total_available: u64,
    pub view: View,
}

pub fn merge(
    snapshots: &mut [Option<Snapshot>],
    results: Vec<Result<Snapshot>>,
    diagnostics: bool,
) -> Poll {
    let mut reachable = 0;
    let mut extra = 0;
    let mut merged = BTreeMap::new();
    let mut view = View {
        complete: true,
        oldest_poll_ms: i64::MAX,
        ..View::default()
    };
    for (source, (slot, result)) in snapshots.iter_mut().zip(results).enumerate() {
        match result {
            Ok(snapshot) => {
                *slot = Some(snapshot);
                reachable += 1;
            }
            Err(_)
                if slot
                    .as_ref()
                    .is_some_and(|s| s.received.elapsed() >= MAX_AGE) =>
            {
                *slot = None
            }
            Err(_) => {}
        }
        let Some(snapshot) = slot else { continue };
        // Even a negative answer (no copy at this validator) can go stale.
        view.oldest_poll_ms = view.oldest_poll_ms.min(snapshot.polled_at_ms);
        let size = snapshot.rows.len() as u64;
        extra += snapshot.total.saturating_sub(size);
        view.complete &= snapshot.total == size;
        for row in &snapshot.rows {
            let Some(sig) = row["sig"].as_str().filter(|s| !s.is_empty()) else {
                view.complete = false;
                continue;
            };
            let previous = merged.entry(sig.to_owned()).or_insert_with(|| row.clone());
            if previous["isRejected"] == true && row["isRejected"] != true {
                *previous = row.clone();
            }
            if diagnostics {
                let holders = view.holders.entry(sig.to_owned()).or_default();
                if holders.last().is_some_and(|h| h.source == source) {
                    view.complete = false;
                    continue;
                }
                holders.push(Holder {
                    source,
                    polled_at_ms: snapshot.polled_at_ms,
                    bound: row["validAfterBlockNumber"].as_i64(),
                    rejected: row["isRejected"] == true,
                    observation: snapshot.observations.get(sig).copied(),
                });
            }
        }
    }
    // Keep cached rows for the normal pending view, but a failed or capped
    // poll cannot establish that we have seen every holder.
    view.complete &= reachable == snapshots.len();
    Poll {
        reachable,
        total_available: merged.len() as u64 + extra,
        rows: merged.into_values().collect(),
        view,
    }
}

#[derive(Clone, Default)]
pub struct Diagnostics(Arc<RwLock<View>>);

impl Diagnostics {
    pub fn publish(&self, view: Option<View>) {
        *self.0.write().expect("pending view") = view.unwrap_or_default();
    }

    pub async fn lookup(&self, db: &PgPool, sig: &str) -> Result<Option<Value>, sqlx::Error> {
        // A stale validator buffer may still advertise an indexed deployment.
        let row: Option<(Option<i64>, bool)> = sqlx::query_as(
            "SELECT valid_after_block_number, COALESCE(is_rejected, false)
             FROM pending_deploys WHERE sig = $1
             AND NOT EXISTS (SELECT 1 FROM deployments WHERE deploy_id = $1)",
        )
        .bind(sig)
        .fetch_optional(db)
        .await?;
        Ok(row.map(|(bound, rejected)| {
            self.0.read().expect("pending view").describe(
                sig,
                bound,
                rejected,
                Utc::now().timestamp_millis(),
            )
        }))
    }
}

impl View {
    pub(crate) fn describe(
        &self,
        sig: &str,
        bound: Option<i64>,
        rejected: bool,
        now: i64,
    ) -> Value {
        let earliest = bound.filter(|n| *n >= 0).and_then(|n| n.checked_add(1));
        let holders = self.holders.get(sig).map(Vec::as_slice).unwrap_or_default();
        let fresh = |ms| {
            now.checked_sub(ms)
                .is_some_and(|age| (0..MAX_AGE.as_millis() as i64).contains(&age))
        };
        let complete = self.complete
            && fresh(self.oldest_poll_ms)
            && !holders.is_empty()
            && holders
                .iter()
                .all(|h| fresh(h.polled_at_ms) && h.bound == bound);
        let mut deferred = complete && !rejected && earliest.is_some();
        let mut sources = Vec::with_capacity(holders.len());
        for h in holders {
            let evidence = h.observation.filter(|o| {
                o.observed_at_ms <= h.polled_at_ms
                    && fresh(o.observed_at_ms)
                    && o.proposal_height.is_none_or(|height| height >= 0)
                    && (o.proposal_height.is_some() || o.decision.is_some())
            });
            deferred &= !h.rejected
                && evidence
                    .zip(bound)
                    .is_some_and(|(o, n)| o.supports_deferral(n));
            sources.push(json!({
                "polled_at_ms": h.polled_at_ms, "is_rejected": h.rejected, "observation": evidence,
            }));
        }
        json!({
            "valid_after_block_number": bound,
            "earliest_possible_height": earliest,
            "is_rejected": rejected,
            "defer_reason": if deferred { "height" } else { "unknown" },
            "coverage_complete": complete,
            "holders": sources,
        })
    }
}

#[cfg(test)]
mod tests;
