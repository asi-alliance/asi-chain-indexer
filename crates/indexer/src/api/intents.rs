//! An intent describes signed source, never the outcome of a vault call.
#[cfg(test)]
pub(super) mod tests;
use super::{ApiError, HttpResult, Shared, reads::safe_integers};
use crate::storage::{human, valid_vault_address};
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use std::sync::LazyLock;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Params {
    before: Option<String>,
    limit: Option<u32>,
}

pub(super) async fn list(State(s): State<Shared>, Query(q): Query<Params>) -> HttpResult {
    Ok(Json(load(&s.db, q).await?).into_response())
}

async fn load(pool: &PgPool, q: Params) -> Result<Value, ApiError> {
    let bad = || ApiError(StatusCode::BAD_REQUEST, "Invalid intent pagination");
    let limit = q.limit.unwrap_or(20).min(100);
    if limit == 0 {
        return Err(bad());
    }
    let (height, id) = match q.before.as_deref() {
        Some(cursor) => {
            let (height, id) = cursor.split_once(':').ok_or_else(bad)?;
            let height = height.parse::<i64>().map_err(|_| bad())?;
            if height < 0 || id.is_empty() || id.len() > 200 {
                return Err(bad());
            }
            (Some(height), Some(id))
        }
        None => (None, None),
    };

    // Bound the candidate window before looking up replay evidence. A call
    // belongs to its initiating deploy even if a different deploy completes it.
    let mut rows = sqlx::query(
        "SELECT d.deploy_id, d.block_number, d.block_hash, d.timestamp, d.deployer_address,
                b.token_decimals, b.finalization_status,
                CASE WHEN octet_length(d.term) <= 8192
                    AND NOT EXISTS (SELECT 1 FROM native_transfer_calls c WHERE c.deploy_id=d.deploy_id)
                    AND NOT EXISTS (SELECT 1 FROM transfers t WHERE t.deploy_id=d.deploy_id)
                    THEN d.term END AS term
         FROM (
            SELECT deploy_id, block_number, block_hash, timestamp, deployer_address, term
            FROM deployments
            WHERE deployment_type='asi_transfer' AND errored=false AND error_message IS NULL
              AND status IN ('included','finalized')
              AND ($1::bigint IS NULL OR (block_number, deploy_id) < ($1, $2))
            ORDER BY block_number DESC, deploy_id DESC LIMIT $3
         ) d JOIN blocks b USING (block_hash)
         ORDER BY d.block_number DESC, d.deploy_id DESC",
    )
    .bind(height)
    .bind(id)
    .bind(i64::from(limit) + 1)
    .fetch_all(pool)
    .await?;

    let mut next = None;
    if rows.len() > limit as usize {
        rows.pop();
        let last = &rows[limit as usize - 1];
        next = Some(format!(
            "{}:{}",
            last.try_get::<i64, _>("block_number")?,
            last.try_get::<&str, _>("deploy_id")?
        ));
    }
    let mut intents = Vec::new();
    for row in rows {
        let Some(term) = row.try_get::<Option<&str>, _>("term")? else {
            continue;
        };
        let sender: &str = row.try_get("deployer_address")?;
        let decimals: i32 = row.try_get("token_decimals")?;
        let Some((recipient, raw, amount)) = parse(term, sender, decimals) else {
            continue;
        };
        intents.push(json!({
            "deploy_id": row.try_get::<&str, _>("deploy_id")?,
            "block_number": row.try_get::<i64, _>("block_number")?,
            "block_hash": row.try_get::<&str, _>("block_hash")?,
            "timestamp": row.try_get::<i64, _>("timestamp")?,
            "block_finalization_status": row.try_get::<&str, _>("finalization_status")?,
            "verification": "unverified",
            "from_address": sender, "to_address": recipient,
            "requested_amount_dust": raw, "requested_amount_asi": amount, "token_decimals": decimals,
        }));
    }
    let mut page = json!({"intents": intents, "next_cursor": next});
    safe_integers(&mut page);
    Ok(page)
}

// Match the complete single-transfer templates. A substring match alone would
// also accept comments, unrelated vaults, multiple calls and dead branches.
const CLIENT: &str = r#"new deployId(`rho:rchain:deployId`), deployerId(`rho:system:deployerId`),
    $body
    } |
    for (@(false, errorMsg) <- vaultCh) {
        resultCh!(("error", "Sender vault error", errorMsg))
    } |
    for (@(false, errorMsg) <- toVaultCh) {
        resultCh!(("error", "Recipient vault error", errorMsg))
    }
    } |
    for (@result <- resultCh) { deployId!(result) }
}"#;

const SDK: &str = r#"new deployerId(`rho:system:deployerId`), stdout(`rho:io:stdout`),
    $body |
    for (@result <- resultCh) {
        match result {
            (true, Nil) => { stdout!(("Transfer successful:", $amount, "tokens")) }
            (false, reason) => { stdout!(("Transfer failed:", reason)) }
        }
    }
    } |
    for (@(false, errorMsg) <- vaultCh) {
        stdout!(("Sender vault error:", errorMsg))
    } |
    for (@(false, errorMsg) <- toVaultCh) {
        stdout!(("Destination vault error:", errorMsg))
    }
    }
}"#;

const BODY: &str = r#"rl(`rho:registry:lookup`), systemVaultCh, vaultCh, toVaultCh,
    systemVaultKeyCh, resultCh
    in {
    rl!(`rho:vault:system`, *systemVaultCh) |
    for (@(_, SystemVault) <- systemVaultCh) {
    @SystemVault!("findOrCreate", "$from", *vaultCh) |
    @SystemVault!("findOrCreate", "$to", *toVaultCh) |
    @SystemVault!("deployerAuthKey", *deployerId, *systemVaultKeyCh) |
    for (@(true, vault) <- vaultCh; key <- systemVaultKeyCh; @(true, toVault) <- toVaultCh) {
        @vault!("transfer", "$to", $amount, *key, *resultCh)"#;

fn template(pattern: &str, from: &str, to: &str, amount: &str) -> String {
    pattern
        .replace("$body", BODY)
        .replace("$from", from)
        .replace("$to", to)
        .replace("$amount", amount)
}

fn parse<'a>(term: &'a str, sender: &str, decimals: i32) -> Option<(&'a str, &'a str, String)> {
    static CALL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"@vault!\("transfer",\s+"([a-zA-Z0-9]{40,54})",\s+([0-9]{1,78}n?),"#).unwrap()
    });
    let (_, [to, literal]) = CALL.captures(term)?.extract();
    if !valid_vault_address(sender) || !valid_vault_address(to) {
        return None;
    }
    let raw = literal.strip_suffix('n').unwrap_or(literal);
    if raw == "0" || (raw == literal && raw.parse::<i64>().is_err()) {
        return None;
    }
    let amount = human(raw, decimals).ok()?;
    let pattern = if term.contains("rho:rchain:deployId") {
        CLIENT
    } else {
        SDK
    };
    let expected = template(pattern, sender, to, literal);
    term.split_ascii_whitespace()
        .eq(expected.split_ascii_whitespace())
        .then_some((to, raw, amount))
}
