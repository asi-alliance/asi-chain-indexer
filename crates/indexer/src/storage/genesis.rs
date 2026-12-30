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

const REV_MINT: &str = r#"new revGenesis(`rho:rev:genesis`), ret in { revGenesis!("mint","#;

// rev_stacks_generator emits one complete mint per batch. Never scan an
// arbitrary Rholang program for matching tuples, or index the separate bonds call.
fn native_allocations(deploys: &[Value]) -> Result<Vec<(String, String)>> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for d in deploys {
        let term = d["term"].as_str().unwrap_or("").trim();
        let Some(body) = term.strip_prefix(REV_MINT) else {
            continue;
        };
        if d["errored"].as_bool() == Some(true)
            || d["systemDeployError"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        {
            continue;
        }
        let list = body
            .strip_prefix(" [(")
            .and_then(|s| s.strip_suffix(")], *ret) }"))
            .context("invalid native genesis mint")?;
        for entry in list.split("), (") {
            let (address, amount) = entry
                .strip_prefix('"')
                .and_then(|s| s.split_once("\", "))
                .context("invalid native genesis allocation")?;
            ensure!(
                valid_vault_address(address),
                "invalid native genesis address"
            );
            ensure!(seen.insert(address), "duplicate native genesis address");
            let raw = unsigned(amount.strip_suffix('n').unwrap_or(amount))?;
            ensure!(raw != "0", "zero native genesis allocation");
            result.push((address.to_owned(), raw.to_owned()));
        }
    }
    // The database retains deploy IDs but no batch order. Keep synthetic IDs
    // stable when a repair returns the same signed batches in another order.
    result.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(result)
}

// A repair may add missing synthetic rows, but must never accept changed source
// terms for existing deploy IDs, or replace the signed block's bond amounts.
async fn check_native_replay(
    db: &mut PgConnection,
    hash: &str,
    deploys: &[Value],
    bonds: &[Value],
) -> Result<()> {
    let mut expected_bonds = json!(bonds);
    integer_json(&mut expected_bonds);
    let matches: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(SELECT FROM blocks WHERE block_hash=$1 AND block_number=0
               AND version=7 AND bonds_map=$2)
           AND NOT EXISTS (
               SELECT FROM jsonb_to_recordset($3) AS x(sig text,term text,errored bool,"systemDeployError" text)
               LEFT JOIN deployments d ON d.block_hash=$1 AND d.deploy_id=x.sig
               WHERE d.deploy_id IS NULL OR d.term IS DISTINCT FROM coalesce(x.term,'')
                 OR d.deployment_type IN ('genesis_bond','genesis_mint')
                 OR d.errored IS DISTINCT FROM (coalesce(x.errored,false) OR coalesce(x."systemDeployError",'')<>'')
           )"#,
    )
    .bind(hash)
    .bind(expected_bonds)
    .bind(sqlx::types::Json(deploys))
    .fetch_one(db)
    .await?;
    ensure!(matches, "native genesis replay differs from stored inputs");
    Ok(())
}

pub(super) async fn store(
    db: &mut PgConnection,
    hash: &str,
    time: i64,
    decimals: i32,
    deploys: &[Value],
    info: &Value,
    repairing: bool,
) -> Result<u64> {
    let bonds = items(info, "bonds")?;
    let native = number(&info["version"]) == Some(7);
    let wallets = if native {
        ensure!(
            number(&info["blockNumber"]) == Some(0) && parent_list(info)?.is_empty(),
            "native genesis must be parentless at height zero"
        );
        if let Some(count) = info.get("deployCount") {
            ensure!(
                number(count) == Some(deploys.len() as i64),
                "incomplete native genesis"
            );
        }
        if repairing {
            check_native_replay(db, hash, deploys, bonds).await?;
        }
        native_allocations(deploys)?
    } else {
        allocations(deploys)?
    };
    let mut liquid = BigUint::default();
    let mut rows = vec![];
    let mut balances = BTreeMap::new();
    for (i, (addr, raw)) in wallets.into_iter().enumerate() {
        if native {
            liquid += raw.parse::<BigUint>()?;
        }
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
    if native {
        ensure!(
            (liquid + &total).bits() <= 256,
            "native genesis supply exceeds uint256"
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

#[cfg(test)]
fn mint(entries: &str) -> Value {
    json!({"term": format!(r#"new revGenesis(`rho:rev:genesis`), ret in {{ revGenesis!("mint", [{entries}], *ret) }}"#)})
}

#[test]
fn native_mints_require_complete_successful_batches() -> Result<()> {
    let a = asi_address(&format!("{:0128x}", 1));
    let b = asi_address(&format!("{:0128x}", 2));
    let c = asi_address(&format!("{:0128x}", 3));
    let first = mint(&format!(r#"("{a}", 1), ("{b}", 9223372036854775807)"#));
    let next = mint(&format!(r#"("{c}", 1000000000000000000000000n)"#));
    let mut failed = first.clone();
    failed["errored"] = json!(true);
    let mut rejected = next.clone();
    rejected["systemDeployError"] = json!("failed");
    let fake = json!({"term": format!("// {}", required(&first, "term")?)});
    let mut expected = vec![
        (a.clone(), "1".into()),
        (b, "9223372036854775807".into()),
        (c, "1000000000000000000000000".into()),
    ];
    expected.sort_unstable();
    assert_eq!(
        native_allocations(&[first.clone(), failed, rejected, fake, next.clone()])?,
        expected
    );
    assert_eq!(native_allocations(&[next, first.clone()])?, expected);
    assert!(allocations(std::slice::from_ref(&first))?.is_empty());
    assert!(native_allocations(&[first.clone(), first]).is_err());
    for bad in [
        format!(r#"("{a}", 1), ("{a}", -1)"#),
        format!(r#"("{a}", 0)"#),
        format!(r#"("{a}", {MAX_UINT}0n)"#),
        format!(r#"("{a}", 1), Nil"#),
        format!(r#"("{a}a", 1)"#),
    ] {
        assert!(native_allocations(&[mint(&bad)]).is_err());
    }
    Ok(())
}

#[cfg(test)]
pub(super) async fn check_native_genesis(pool: &PgPool) -> Result<()> {
    crate::migrate::migrator().run(pool).await?;
    let store = Store::new(pool.clone(), 18, 0, Arc::default())
        .with_profile(crate::node::Profile::CaCanary)
        .with_transfer_extraction(false);
    let allowed = HashSet::new();
    let pk = format!("04{:0128x}", 1);
    let address = asi_address(&pk);
    let mut wallets = mint(&format!(r#"("{address}", 100000000000000000001n)"#));
    wallets["sig"] = json!("wallets");
    let bonds = format!(
        r#"new revGenesis(`rho:rev:genesis`), ret in {{ revGenesis!("bonds", [("{pk}".hexToBytes(), 42)], *ret) }}"#
    );
    let genesis = json!({
        "blockInfo": {"blockHash":"native","blockNumber":0,"version":7,"timestamp":1,
                      "deployCount":2,"bonds":[{"validator":pk,"stake":"42"}]},
        "deploys": [wallets, {"sig":"bonds","term":bonds}],
    });
    let mut invalid = genesis.clone();
    invalid["blockInfo"]["parentsHashList"] = json!(["parent"]);
    ensure!(store.index_block(&invalid, None, &allowed).await.is_err());
    invalid = genesis.clone();
    invalid["deploys"][0]["term"] = mint(&format!(r#"("{address}", {MAX_UINT}n)"#))["term"].clone();
    ensure!(store.index_block(&invalid, None, &allowed).await.is_err());
    ensure!(store.index_block(&genesis, None, &allowed).await?.transfers == 2);
    let snapshot = "SELECT t.id,t.amount_dust::text,trim_scale(t.amount_asi)::text
        FROM transfers t JOIN balance_states b ON b.address=t.to_address AND b.block_hash=t.block_hash
        WHERE t.status='genesis_mint' AND t.token_decimals=18 AND b.unbonded_balance_dust=t.amount_dust";
    let original: (i64, String, String) = sqlx::query_as(snapshot).fetch_one(pool).await?;
    ensure!(original.1 == "100000000000000000001" && original.2 == "100.000000000000000001");
    let mut forged = genesis.clone();
    forged["deploys"][0]["term"] = mint(&format!(r#"("{address}", 1)"#))["term"].clone();
    ensure!(store.repair_block(&forged, None, &allowed).await.is_err());
    forged = genesis.clone();
    forged["blockInfo"]["bonds"][0]["stake"] = json!("99");
    ensure!(store.repair_block(&forged, None, &allowed).await.is_err());
    forged = genesis.clone();
    forged["blockInfo"]["version"] = json!(1);
    ensure!(store.repair_block(&forged, None, &allowed).await.is_err());
    forged = genesis.clone();
    forged["deploys"].as_array_mut().unwrap().remove(0);
    forged["blockInfo"]["deployCount"] = json!(1);
    ensure!(store.repair_block(&forged, None, &allowed).await.is_err());
    ensure!(
        sqlx::query_as::<_, (i64, String, String)>(snapshot)
            .fetch_one(pool)
            .await?
            == original
    );
    // Reproduce a database that originally indexed only the genesis bonds.
    sqlx::raw_sql(
        "DELETE FROM transfers WHERE status='genesis_mint';
         DELETE FROM deployments WHERE deployment_type='genesis_mint';
         DELETE FROM balance_states WHERE unbonded_balance_dust>0;",
    )
    .execute(pool)
    .await?;
    store.repair_block(&genesis, None, &allowed).await?;
    let restored: (i64, String, String) = sqlx::query_as(snapshot).fetch_one(pool).await?;
    ensure!(restored.1 == original.1 && restored.2 == original.2);
    for _ in 0..2 {
        store.repair_block(&genesis, None, &allowed).await?;
        let after: (i64, String, String) = sqlx::query_as(snapshot).fetch_one(pool).await?;
        ensure!(after == restored);
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(*) FILTER(WHERE status='genesis_bond' AND amount_dust=42) FROM transfers"
        ).fetch_one(pool).await?;
        ensure!(counts == (2, 1));
    }
    Ok(())
}
