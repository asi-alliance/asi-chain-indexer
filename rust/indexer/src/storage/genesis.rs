use super::*;
use num_bigint::BigUint;
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::LazyLock;

const POS: &str = "1111gW5kkGxHg7xDg6dRkZx2f7qxTizJzaCH9VEM1oJKWRvSX9Sk5";
static COMMENTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)/\*.*?\*/|//[^\n]*").unwrap());
static LIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)match\s*\[(.*?)\]\s*\{\s*vaults\s*=>").unwrap());
static ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\(\s*"([1-9A-HJ-NP-Za-km-z]{50,60})"\s*,\s*([0-9]+)n?\s*\)"#).unwrap()
});

fn allocations(deploys: &[Value]) -> Result<Vec<(String, String)>> {
    let mut result = vec![];
    let mut seen = HashMap::new();
    for d in deploys {
        let term = d["term"].as_str().unwrap_or("");
        if d["errored"].as_bool() == Some(true)
            || !term.contains("initVault!(*vault, addr, initialBalance)")
        {
            continue;
        }
        let clean = COMMENTS.replace_all(term, "");
        for list in LIST.captures_iter(&clean) {
            let mut found = false;
            for entry in ENTRY.captures_iter(&list[1]) {
                let addr = &entry[1];
                let digits = entry[2].trim_start_matches('0');
                let raw = unsigned(if digits.is_empty() { "0" } else { digits })?;
                ensure!(
                    seen.insert(addr.to_owned(), raw.to_owned())
                        .is_none_or(|old| old == raw),
                    "ambiguous genesis allocations for repeated address"
                );
                result.push((addr.to_owned(), raw.to_owned()));
                found = true;
            }
            ensure!(found, "unsupported genesis vault allocation list");
        }
    }
    Ok(result)
}
pub(super) async fn store(
    db: &mut PgConnection,
    hash: &str,
    time: i64,
    decimals: i32,
    deploys: &[Value],
    bonds: &[Value],
    repairing: bool,
) -> Result<u64> {
    let mut rows = vec![];
    let mut balances = BTreeMap::new();
    for (i, (addr, raw)) in allocations(deploys)?.into_iter().enumerate() {
        let scaled = human(&raw, decimals)?;
        rows.push(json!({"id":format!("genesis_allocation_{}",i+1),"pk":"0".repeat(64),"src":"genesis","dst":addr,"term":format!("Genesis ASI allocation to {addr}: {scaled} ASI"),"kind":"genesis_mint","raw":raw,"scaled":scaled}));
        balances.insert(addr, json!({"raw":raw,"scaled":scaled,"bonded":false}));
    }
    let mut total = BigUint::default();
    let mut i = 0;
    for b in bonds {
        let pk = required(b, "validator")?;
        let raw = raw_amount(&b["stake"])?;
        if raw == "0" {
            continue;
        }
        let addr = asi_address(pk);
        ensure!(addr != pk, "invalid genesis validator public key");
        let scaled = human(&raw, decimals)?;
        total += raw.parse::<BigUint>()?;
        i += 1;
        rows.push(json!({"id":format!("genesis_bond_{i}"),"pk":pk,"src":addr,"dst":POS,"term":format!("Genesis validator bond: {scaled} ASI staked"),"kind":"genesis_bond","raw":raw,"scaled":scaled}));
        ensure!(
            balances
                .insert(
                    pk.to_owned(),
                    json!({"raw":raw,"scaled":scaled,"bonded":true})
                )
                .is_none(),
            "duplicate genesis balance"
        );
    }
    let raw = total.to_string();
    ensure!(
        balances
            .insert(
                POS.to_owned(),
                json!({"raw":raw,"scaled":human(&raw,decimals)?,"bonded":true})
            )
            .is_none(),
        "duplicate PoS genesis balance"
    );
    if repairing {
        repair::prepare_movements(db).await?;
    }
    for batch in rows.chunks(512) {
        let changed=sqlx::query("INSERT INTO deployments AS d(deploy_id,block_number,block_hash,deployer,deployer_address,term,timestamp,sig,deployment_type,deployment_action,errored,status)
            SELECT id,0,$2,pk,src,term,$3,id,kind,kind,false,'included' FROM jsonb_to_recordset($1) r(id text,pk text,src text,term text,kind text)
            ON CONFLICT(deploy_id) DO UPDATE SET
              (block_number,deployer,deployer_address,term,timestamp,sig,deployment_type,deployment_action,errored,status,
               sig_algorithm,phlo_price,phlo_limit,phlo_cost,valid_after_block_number,error_message,seq_num,shard_id)=
              (0,excluded.deployer,excluded.deployer_address,excluded.term,excluded.timestamp,excluded.sig,excluded.deployment_type,
               excluded.deployment_action,false,'included',excluded.sig_algorithm,excluded.phlo_price,excluded.phlo_limit,excluded.phlo_cost,NULL,NULL,NULL,NULL)
            WHERE $4 AND d.block_hash=excluded.block_hash AND d.deployment_type IN ('genesis_bond','genesis_mint')")
            .bind(sqlx::types::Json(batch)).bind(hash).bind(time).bind(repairing).execute(&mut *db).await?;
        ensure!(
            changed.rows_affected() == batch.len() as u64,
            "genesis deployment collides with an existing deployment"
        );
        if repairing {
            sqlx::query("INSERT INTO pg_temp.indexer_repair_movements(deploy,idx,src,pk,dst,raw,scaled,decimals,status)
                SELECT id,0,src,CASE WHEN kind='genesis_bond' THEN pk END,dst,raw,scaled,$2,kind
                FROM jsonb_to_recordset($1) r(id text,src text,pk text,dst text,raw numeric,scaled numeric,kind text)")
                .bind(sqlx::types::Json(batch)).bind(decimals).execute(&mut *db).await?;
        } else {
            sqlx::query("INSERT INTO transfers(token_decimals,event_index,timestamp,deploy_id,block_hash,block_number,from_address,from_public_key,to_address,amount_dust,amount_asi,status) SELECT $2,0,$3,id,$4,0,src,CASE WHEN kind='genesis_bond' THEN pk END,dst,raw,scaled,kind FROM jsonb_to_recordset($1) r(id text,src text,pk text,dst text,raw numeric,scaled numeric,kind text)")
            .bind(sqlx::types::Json(batch)).bind(decimals).bind(time).bind(hash).execute(&mut *db).await?;
        }
    }
    if repairing {
        repair::apply_movements(
            db,
            BlockRef {
                hash,
                height: 0,
                time,
                decimals,
            },
            None,
        )
        .await?;
        sqlx::query("DELETE FROM deployments d WHERE d.block_hash=$1 AND d.deployment_type IN ('genesis_bond','genesis_mint')
            AND NOT EXISTS(SELECT FROM pg_temp.indexer_repair_movements w WHERE w.deploy=d.deploy_id)")
            .bind(hash).execute(&mut *db).await?;
        sqlx::query("DELETE FROM balance_states WHERE block_hash=$1 AND address<>ALL($2)")
            .bind(hash)
            .bind(balances.keys().collect::<Vec<_>>())
            .execute(&mut *db)
            .await?;
    }
    let balances = balances
        .into_iter()
        .map(|(addr, mut b)| {
            b["addr"] = json!(addr);
            b
        })
        .collect::<Vec<_>>();
    for batch in balances.chunks(512) {
        sqlx::query("INSERT INTO balance_states AS b(token_decimals,address,block_hash,block_number,unbonded_balance_dust,unbonded_balance_asi,bonded_balance_dust,bonded_balance_asi)
            SELECT $2,addr,$3,0,CASE WHEN bonded THEN 0 ELSE raw END,CASE WHEN bonded THEN 0 ELSE scaled END,CASE WHEN bonded THEN raw ELSE 0 END,CASE WHEN bonded THEN scaled ELSE 0 END FROM jsonb_to_recordset($1) r(addr text,raw numeric,scaled numeric,bonded bool)
            ON CONFLICT(address,block_hash) DO UPDATE SET
              (token_decimals,block_number,unbonded_balance_dust,unbonded_balance_asi,bonded_balance_dust,bonded_balance_asi,updated_at)=
              (excluded.token_decimals,0,excluded.unbonded_balance_dust,excluded.unbonded_balance_asi,excluded.bonded_balance_dust,excluded.bonded_balance_asi,now())
            WHERE (b.token_decimals,b.block_number,b.unbonded_balance_dust,b.unbonded_balance_asi,b.bonded_balance_dust,b.bonded_balance_asi)
              IS DISTINCT FROM (excluded.token_decimals,0,excluded.unbonded_balance_dust,excluded.unbonded_balance_asi,excluded.bonded_balance_dust,excluded.bonded_balance_asi)")
            .bind(sqlx::types::Json(batch)).bind(decimals).bind(hash).execute(&mut *db).await?;
    }
    Ok(rows.len() as u64)
}
