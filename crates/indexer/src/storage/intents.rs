//! Source-derived transfer hints for blocks indexed without replay extraction.
use super::*;
use regex::Regex;
use sqlx::PgConnection;
use std::sync::LazyLock;

// Match the complete single-transfer templates. A substring match alone would
// also accept comments, unrelated vaults, multiple calls and dead branches.
pub(super) const CLIENT: &str = r#"new deployId(`rho:rchain:deployId`), deployerId(`rho:system:deployerId`),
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

pub(super) const SDK: &str = r#"new deployerId(`rho:system:deployerId`), stdout(`rho:io:stdout`),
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

pub(super) fn template(pattern: &str, from: &str, to: &str, amount: &str) -> String {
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

struct BlockSource<'a> {
    hash: &'a str,
    height: i64,
    timestamp: i64,
}

struct DeploySource<'a> {
    deploy: &'a str,
    pk: &'a str,
    sender: &'a str,
    term: &'a str,
}

fn row(block: &BlockSource<'_>, deploy: &DeploySource<'_>, decimals: i32) -> Option<Value> {
    if deploy.term.len() > 8192 || !deploy.term.contains("@vault!(\"transfer\"") {
        return None;
    }
    let (to, raw, amount) = parse(deploy.term, deploy.sender, decimals)?;
    Some(json!({
        "deploy": deploy.deploy,
        "hash": block.hash,
        "height": block.height,
        "ts": block.timestamp,
        "src": deploy.sender,
        "pk": deploy.pk,
        "dst": to,
        "raw": raw,
        "scaled": amount,
        "dec": decimals,
    }))
}

pub(super) async fn insert_rows(db: &mut PgConnection, rows: &[Value]) -> Result<u64> {
    let mut changed = 0;
    for batch in rows.chunks(512) {
        let result = sqlx::query(
            r#"INSERT INTO transfers(deploy_id,block_hash,block_number,event_index,native_result_id,
                from_address,from_public_key,to_address,amount_dust,amount_asi,token_decimals,
                timestamp,status,created_at)
            SELECT deploy,hash,height,0,NULL,src,pk,dst,raw,scaled,dec,ts,'unverified',
                   to_timestamp(ts::double precision / 1000.0) AT TIME ZONE 'UTC'
            FROM jsonb_to_recordset($1) r(deploy text,hash text,height bigint,ts bigint,src text,
                pk text,dst text,raw numeric,scaled numeric,dec int)
            WHERE NOT EXISTS (SELECT 1 FROM transfers t
                    WHERE t.deploy_id=r.deploy AND t.status IS DISTINCT FROM 'unverified')
              AND NOT EXISTS (SELECT 1 FROM native_transfer_calls c WHERE c.deploy_id=r.deploy)
            ON CONFLICT (deploy_id,event_index) DO UPDATE SET
                block_hash=EXCLUDED.block_hash,block_number=EXCLUDED.block_number,
                from_address=EXCLUDED.from_address,from_public_key=EXCLUDED.from_public_key,
                to_address=EXCLUDED.to_address,amount_dust=EXCLUDED.amount_dust,
                amount_asi=EXCLUDED.amount_asi,token_decimals=EXCLUDED.token_decimals,
                timestamp=EXCLUDED.timestamp,created_at=EXCLUDED.created_at
            WHERE transfers.status='unverified'"#,
        )
        .bind(sqlx::types::Json(batch))
        .execute(&mut *db)
        .await?;
        changed += result.rows_affected();
    }
    Ok(changed)
}

pub(super) async fn store_terms(
    db: &mut PgConnection,
    hash: &str,
    height: i64,
    timestamp: i64,
    deploys: &[Value],
    decimals: i32,
) -> Result<u64> {
    let mut rows = Vec::new();
    for d in deploys {
        if d["errored"].as_bool().unwrap_or(false)
            || d["systemDeployError"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        {
            continue;
        }
        if !matches!(
            d["status"].as_str().unwrap_or("included"),
            "included" | "finalized"
        ) {
            continue;
        }
        let term = d["term"].as_str().unwrap_or("");
        let deploy = d["sig"].as_str().unwrap_or("");
        if deploy.is_empty() {
            continue;
        }
        let pk = d["deployer"]
            .as_str()
            .or_else(|| d["sender"].as_str())
            .unwrap_or("");
        let sender = asi_address(pk);
        let block = BlockSource {
            hash,
            height,
            timestamp,
        };
        let source = DeploySource {
            deploy,
            pk,
            sender: &sender,
            term,
        };
        if let Some(row) = row(&block, &source, decimals) {
            rows.push(row);
        }
    }
    insert_rows(db, &rows).await
}

pub(super) async fn reconcile_buckets(db: &mut PgConnection, rows: &[Value]) -> Result<()> {
    // Serialize the recount with refresh_network_metrics_buckets, including
    // jobs that complete long after the incremental refresh window moved on.
    sqlx::query("SELECT pg_advisory_xact_lock(14852, 705)")
        .execute(&mut *db)
        .await?;
    for batch in rows.chunks(512) {
        // Build one multirange of integer millisecond points per batch. A
        // bucket can overlap it only once, even with duplicate inputs. An
        // unbounded upper limit represents the last bigint without overflow.
        sqlx::query(
            r#"UPDATE network_metrics_buckets b
            SET transfers_count = (
                SELECT count(*) FROM transfers t
                WHERE t.timestamp >= floor(extract(epoch FROM b.bucket_start) * 1000)::bigint
                  AND t.timestamp < floor(extract(epoch FROM b.bucket_end) * 1000)::bigint
            )
            WHERE CASE WHEN b.bucket_end > b.bucket_start THEN int8range(
                floor(extract(epoch FROM b.bucket_start) * 1000)::bigint,
                floor(extract(epoch FROM b.bucket_end) * 1000)::bigint, '[)')
            END && (
                SELECT range_agg(int8range(ts, CASE WHEN ts < 9223372036854775807 THEN ts + 1 END, '[)'))
                FROM jsonb_to_recordset($1) r(ts bigint) WHERE ts IS NOT NULL
            )"#,
        )
        .bind(sqlx::types::Json(batch))
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

type BackfillRow = (String, String, i64, String, String, String, i32, i64);

impl Store {
    /// Fill source-derived hints for deployments that predate fallback storage.
    /// This command reads only PostgreSQL and never contacts an observer.
    pub async fn backfill_transfer_intents(&self) -> Result<u64> {
        let mut cursor = (-1i64, String::new());
        let mut changed = 0;
        loop {
            let rows: Vec<BackfillRow> =
                sqlx::query_as(
                    r#"SELECT d.deploy_id,d.block_hash,d.block_number,d.deployer,d.deployer_address,
                            d.term,b.token_decimals,b.timestamp
                    FROM deployments d JOIN blocks b USING (block_hash)
                    WHERE d.deployment_type='asi_transfer' AND d.errored=false
                      AND d.error_message IS NULL AND d.status IN ('included','finalized')
                      AND octet_length(d.term) <= 8192
                      AND (d.block_number,d.deploy_id) > ($1,$2)
                      AND NOT EXISTS (SELECT 1 FROM transfers t WHERE t.deploy_id=d.deploy_id)
                      AND NOT EXISTS (SELECT 1 FROM native_transfer_calls c WHERE c.deploy_id=d.deploy_id)
                    ORDER BY d.block_number,d.deploy_id LIMIT 500"#,
                )
                .bind(cursor.0)
                .bind(&cursor.1)
                .fetch_all(&self.pool)
                .await?;
            let Some(last) = rows.last() else {
                break;
            };
            cursor = (last.2, last.0.clone());
            let mut out = Vec::new();
            for (deploy, hash, height, pk, sender, term, decimals, timestamp) in rows {
                let block = BlockSource {
                    hash: &hash,
                    height,
                    timestamp,
                };
                let source = DeploySource {
                    deploy: &deploy,
                    pk: &pk,
                    sender: &sender,
                    term: &term,
                };
                if let Some(row) = row(&block, &source, decimals) {
                    out.push(row);
                }
            }
            if !out.is_empty() {
                let mut tx = self.pool.begin().await?;
                let inserted = insert_rows(&mut tx, &out).await?;
                if inserted > 0 {
                    // This batch is in ascending deployment height order.
                    let first = out[0]["height"].as_i64().context("missing intent height")?;
                    crate::replay::mark_gap(&mut *tx, "transfer_unverified_from", first).await?;
                    reconcile_buckets(&mut tx, &out).await?;
                    changed += inserted;
                }
                tx.commit().await?;
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
