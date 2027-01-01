use super::*;
use crate::trace::{DeployEvents, Event, ascii_json};
use sha2::{Digest, Sha256};
use sqlx::Row;

struct Call {
    id: String,
    block: String,
    deploy: String,
    index: i32,
    from: Option<String>,
    to: Option<String>,
    amount: String,
    decimals: i32,
    aliases: Vec<String>,
}
#[derive(Default)]
struct Channel {
    seen: bool,
    fee: bool,
    waiting: Vec<Call>,
}
#[derive(Default)]
struct Writes {
    calls: Vec<Value>,
    results: Vec<Value>,
    aliases: Vec<Value>,
    transfers: Vec<Value>,
}

fn observation_id(hash: &str, deploy: &str, index: i32) -> String {
    let quoted = |s: &str| ascii_json(&serde_json::to_string(s).expect("serializing a string"));
    hex::encode(Sha256::digest(format!(
        "[{}, {}, {}]",
        quoted(hash),
        quoted(deploy),
        index
    )))
}

async fn load_history(
    db: &mut PgConnection,
    hash: &str,
    channels: &[&str],
) -> Result<HashMap<String, Channel>> {
    let mut tracks = HashMap::<String, Channel>::new();
    if channels.is_empty() {
        return Ok(tracks);
    }
    // Restrict recursion to the earliest candidate. Most channels have never appeared before.
    let rows=sqlx::query(r"WITH RECURSIVE candidates AS MATERIALIZED
        (SELECT c.*,b.block_number FROM native_transfer_calls c JOIN blocks b USING(block_hash) WHERE return_channel=ANY($2) AND c.block_hash<>$1),
        boundary AS (SELECT min(block_number) AS floor FROM candidates),
        ancestors(hash) AS (SELECT parent_hash FROM block_parents,boundary WHERE block_hash=$1 AND floor IS NOT NULL UNION
          SELECT p.parent_hash FROM block_parents p JOIN ancestors a ON a.hash=p.block_hash JOIN blocks b ON b.block_hash=p.block_hash CROSS JOIN boundary WHERE b.block_number>floor)
        SELECT c.*,EXISTS(SELECT FROM native_transfer_results r JOIN ancestors a ON a.hash=r.block_hash WHERE r.call_id=c.id) AS completed
        FROM candidates c JOIN ancestors a ON a.hash=c.block_hash ORDER BY c.deploy_id,c.event_index,c.return_channel,c.block_hash,c.id")
        .bind(hash).bind(channels).fetch_all(db).await?;
    let mut groups = HashMap::<(String, i32, String), Vec<(Call, bool)>>::new();
    for row in rows {
        let c = Call {
            id: row.try_get("id")?,
            block: row.try_get("block_hash")?,
            deploy: row.try_get("deploy_id")?,
            index: row.try_get("event_index")?,
            from: row.try_get("from_address")?,
            to: row.try_get("to_address")?,
            amount: row.try_get("requested_amount")?,
            decimals: row.try_get("token_decimals")?,
            aliases: vec![],
        };
        groups
            .entry((c.deploy.clone(), c.index, row.try_get("return_channel")?))
            .or_default()
            .push((c, row.try_get("completed")?));
    }
    for ((_, _, channel), group) in groups {
        let tracker = tracks.entry(channel).or_default();
        tracker.seen = true;
        if group.iter().any(|(_, done)| *done) {
            continue;
        }
        let mut group = group.into_iter().map(|(call, _)| call);
        let mut first = group.next().expect("nonempty invocation group");
        for alias in group {
            ensure!(
                first.from == alias.from && first.to == alias.to && first.amount == alias.amount,
                "conflicting duplicate native invocations"
            );
            first.aliases.push(alias.id);
        }
        tracker.waiting.push(first);
    }
    Ok(tracks)
}

impl Writes {
    async fn flush(
        &mut self,
        db: &mut PgConnection,
        hash: &str,
        height: i64,
        time: i64,
        repairing: bool,
    ) -> Result<()> {
        if !self.calls.is_empty() {
            let affected=sqlx::query("INSERT INTO native_transfer_calls AS c(id,block_hash,deploy_id,event_index,return_channel,from_address,to_address,requested_amount,token_decimals,timestamp) SELECT id,$2,deploy,idx,ch,src,dst,raw,dec,$3 FROM jsonb_to_recordset($1) r(id text,deploy text,idx int,ch text,src text,dst text,raw text,dec int)
                ON CONFLICT(id) DO UPDATE SET id=excluded.id WHERE c IS NOT DISTINCT FROM excluded")
                .bind(sqlx::types::Json(&self.calls)).bind(hash).bind(time).execute(&mut *db).await?;
            ensure!(
                affected.rows_affected() == self.calls.len() as u64,
                "native invocation changed during replay"
            );
            self.calls.clear();
        }
        if !self.results.is_empty() {
            let affected=sqlx::query("INSERT INTO native_transfer_results AS r0(id,call_id,block_hash,deploy_id,response_index,phase,success,timestamp) SELECT id,call,$2,deploy,idx,phase,success,$3 FROM jsonb_to_recordset($1) r(id text,call text,deploy text,idx int,phase text,success bool)
                ON CONFLICT(id) DO UPDATE SET id=excluded.id WHERE r0 IS NOT DISTINCT FROM excluded")
                .bind(sqlx::types::Json(&self.results)).bind(hash).bind(time).execute(&mut *db).await?;
            ensure!(
                affected.rows_affected() == self.results.len() as u64,
                "native result changed during replay"
            );
            self.results.clear();
        }
        if !self.aliases.is_empty() {
            sqlx::query("INSERT INTO native_transfer_result_aliases(result_id,call_id) SELECT result,call FROM jsonb_to_recordset($1) r(result text,call text) ON CONFLICT DO NOTHING")
                .bind(sqlx::types::Json(&self.aliases)).execute(&mut *db).await?;
            self.aliases.clear();
        }
        if !self.transfers.is_empty() {
            if repairing {
                sqlx::query("INSERT INTO pg_temp.indexer_repair_movements(deploy,idx,result,src,pk,dst,raw,scaled,decimals,status)
                    SELECT deploy,idx,result,src,pk,dst,raw,scaled,dec,'success' FROM jsonb_to_recordset($1)
                    r(deploy text,idx int,result text,src text,pk text,dst text,raw numeric,scaled numeric,dec int)")
                    .bind(sqlx::types::Json(&self.transfers)).execute(&mut *db).await?;
            } else {
                sqlx::query("INSERT INTO transfers(deploy_id,block_hash,block_number,event_index,native_result_id,from_address,from_public_key,to_address,amount_dust,amount_asi,token_decimals,timestamp,status) SELECT deploy,$2,$3,idx,result,src,pk,dst,raw,scaled,dec,$4,'success' FROM jsonb_to_recordset($1) r(deploy text,idx int,result text,src text,pk text,dst text,raw numeric,scaled numeric,dec int)")
                .bind(sqlx::types::Json(&self.transfers)).bind(hash).bind(height).bind(time).execute(&mut *db).await?;
            }
            self.transfers.clear();
        }
        Ok(())
    }
}
pub(super) async fn reconcile(
    db: &mut PgConnection,
    block: BlockRef<'_>,
    deploys: &[Value],
    reports: Vec<DeployEvents>,
    owned: Option<&HashSet<String>>,
) -> Result<u64> {
    let BlockRef {
        hash,
        height,
        time,
        decimals,
    } = block;
    let channels = reports
        .iter()
        .flat_map(|d| d.events.iter().map(Event::channel))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut tracks = load_history(db, hash, &channels).await?;
    if owned.is_some() {
        repair::prepare_movements(db).await?;
    } else {
        let ids = reports.iter().map(|d| d.id.as_str()).collect::<Vec<_>>();
        sqlx::query("DELETE FROM transfers WHERE deploy_id=ANY($1)")
            .bind(ids)
            .execute(&mut *db)
            .await?;
    }
    let mut total = 0;
    let (mut calls, mut results) = (0i64, 0i64);
    let mut writes = Writes::default();
    for (d, report) in deploys.iter().zip(reports) {
        let deploy = report.id;
        let pk = d["deployer"].as_str().unwrap_or("");
        let address = asi_address(pk);
        let local_calls = i32::try_from(
            report
                .events
                .iter()
                .filter(|e| matches!(e, Event::Call { .. }))
                .count(),
        )?;
        for event in report.events {
            match event {
                Event::Fee { channel } => {
                    let t = tracks.entry(channel).or_default();
                    ensure!(
                        t.waiting.is_empty() && !t.fee,
                        "concurrent native calls share a result channel"
                    );
                    t.fee = true;
                }
                Event::Call {
                    channel,
                    from,
                    to,
                    amount,
                    index,
                } => {
                    calls += 1;
                    let t = tracks.entry(channel.clone()).or_default();
                    ensure!(
                        t.waiting.is_empty() && !t.fee,
                        "concurrent native calls share a result channel"
                    );
                    let id = observation_id(hash, &deploy, index);
                    writes.calls.push(json!({"id":id,"deploy":deploy,"idx":index,"ch":channel,"src":from,"dst":to,"raw":amount,"dec":decimals}));
                    t.seen = true;
                    t.waiting.push(Call {
                        id,
                        block: hash.to_owned(),
                        deploy: deploy.clone(),
                        index,
                        from,
                        to,
                        amount,
                        decimals,
                        aliases: vec![],
                    });
                }
                Event::Response {
                    channel,
                    success,
                    phase,
                    index,
                } => {
                    let Some(t) = tracks.get_mut(&channel) else {
                        continue;
                    };
                    if t.fee {
                        t.fee = false;
                        continue;
                    }
                    if !t.seen {
                        continue;
                    }
                    ensure!(
                        t.waiting.len() == 1,
                        "missing or ambiguous native transfer result"
                    );
                    let call = t.waiting.pop().unwrap();
                    let success = success.context("malformed native transfer result")?;
                    results += 1;
                    let id = observation_id(hash, &deploy, index);
                    writes.results.push(json!({"id":id,"call":call.id,"deploy":deploy,"idx":index,"phase":phase,"success":success}));
                    for alias in call.aliases {
                        writes.aliases.push(json!({"result":id,"call":alias}));
                    }
                    if success {
                        let valid = |a: &Option<String>| {
                            a.as_ref()
                                .is_some_and(|s| !s.is_empty() && s.chars().count() <= 150)
                        };
                        ensure!(
                            valid(&call.from) && valid(&call.to),
                            "malformed successful native transfer identity"
                        );
                        ensure!(call.amount != "0", "successful transfer of zero");
                        let scaled = human(&call.amount, call.decimals)?;
                        let event_index = if call.block == hash && call.deploy == deploy {
                            call.index
                        } else {
                            local_calls
                                .checked_add(index)
                                .context("transfer index overflow")?
                        };
                        let source_key = d["deployer"]
                            .as_str()
                            .filter(|_| call.from.as_deref() == Some(&address));
                        if owned.is_none_or(|set| set.contains(&deploy)) {
                            writes.transfers.push(json!({"deploy":deploy,"idx":event_index,"result":id,"src":call.from,"pk":source_key,"dst":call.to,"raw":call.amount,"scaled":scaled,"dec":call.decimals}));
                            total += 1;
                        }
                    }
                }
            }
            if writes.calls.len() >= 512 || writes.results.len() >= 512 {
                writes
                    .flush(db, hash, height, time, owned.is_some())
                    .await?
            }
        }
    }
    writes
        .flush(db, hash, height, time, owned.is_some())
        .await?;
    if let Some(owned) = owned {
        let observed:(i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM native_transfer_calls WHERE block_hash=$1),(SELECT count(*) FROM native_transfer_results WHERE block_hash=$1)").bind(hash).fetch_one(&mut *db).await?;
        ensure!(
            observed == (calls, results),
            "previously recorded observations are missing from replay"
        );
        repair::apply_movements(db, block, Some(owned)).await?;
    }
    Ok(total)
}

// A target is a duplicate call block or its matching result block. Both
// must be strict ancestors. A block without children cannot be one yet.
// Walk each hash once for the whole batch. A checkpoint can stop a path
// only if it answers every current target, including delayed observations.
// Never remember a negative across a missing parent.
// Retire consumed answers so a long sequence of merges on the same branch
// stores only its latest checkpoint for each unresolved target.
const MERGE_ALIASES: &str = r"
    WITH RECURSIVE candidates AS MATERIALIZED (
        SELECT pair.* FROM native_transfer_repeated_deploys d CROSS JOIN LATERAL (
            SELECT dup.id AS call, dup.block_hash AS call_block,
                   r.id AS result, r.block_hash AS result_block
            FROM native_transfer_calls dup
            JOIN native_transfer_calls c ON (dup.deploy_id,dup.event_index,dup.return_channel) =
                                             (c.deploy_id,c.event_index,c.return_channel)
                                         AND c.id <> dup.id
            JOIN native_transfer_results r ON r.call_id = c.id
            WHERE dup.deploy_id = d.deploy_id AND NOT EXISTS (
                SELECT FROM native_transfer_result_aliases a
                WHERE a.call_id = dup.id AND a.result_id = r.id
            )
            AND dup.block_hash <> $1 AND r.block_hash <> $1
            AND EXISTS (SELECT FROM block_parents WHERE parent_hash = dup.block_hash)
            AND EXISTS (SELECT FROM block_parents WHERE parent_hash = r.block_hash)
            OFFSET 0
        ) pair
    ), targets AS MATERIALIZED (
        SELECT call_block AS hash FROM candidates
        UNION SELECT result_block FROM candidates
    ), boundary AS (
        SELECT min(b.block_number) AS floor
        FROM targets t JOIN blocks b ON b.block_hash = t.hash
    ), checkpoints AS MATERIALIZED (
        SELECT m.merge_hash FROM native_transfer_alias_reach m
        JOIN targets t ON t.hash = m.target_hash
        GROUP BY m.merge_hash HAVING count(*) = (SELECT count(*) FROM targets)
    ), ancestors(hash, height) AS (
        SELECT p.parent_hash, b.block_number
        FROM block_parents p LEFT JOIN blocks b ON b.block_hash = p.parent_hash
        CROSS JOIN boundary WHERE p.block_hash = $1 AND floor IS NOT NULL
        UNION
        SELECT p.parent_hash, b.block_number
        FROM ancestors a JOIN block_parents p ON p.block_hash = a.hash
        LEFT JOIN blocks b ON b.block_hash = p.parent_hash
        CROSS JOIN boundary WHERE a.height > floor
          AND NOT EXISTS (SELECT FROM checkpoints k WHERE k.merge_hash = a.hash)
    ), reached AS MATERIALIZED (
        SELECT t.hash FROM targets t JOIN ancestors a ON a.hash = t.hash
        UNION
        SELECT m.target_hash FROM native_transfer_alias_reach m
        JOIN ancestors a ON a.hash = m.merge_hash WHERE m.reached
    ), pairs AS MATERIALIZED (
        SELECT c.*, x.hash IS NOT NULL AND y.hash IS NOT NULL AS matched
        FROM candidates c LEFT JOIN reached x ON x.hash = c.call_block
                          LEFT JOIN reached y ON y.hash = c.result_block
    ), waiting AS MATERIALIZED (
        SELECT call_block AS hash FROM pairs WHERE NOT matched
        UNION SELECT result_block FROM pairs WHERE NOT matched
    ), remember AS (
        INSERT INTO native_transfer_alias_reach (merge_hash, target_hash, reached)
        SELECT $1, w.hash, r.hash IS NOT NULL
        FROM waiting w LEFT JOIN reached r USING (hash)
        WHERE NOT EXISTS (SELECT FROM ancestors WHERE height IS NULL)
        ON CONFLICT DO NOTHING
    ), retire AS (
        DELETE FROM native_transfer_alias_reach m
        WHERE (m.merge_hash, m.target_hash) IN (
            SELECT r.merge_hash, r.target_hash FROM native_transfer_alias_reach r
            WHERE (r.merge_hash <> $1 AND r.merge_hash IN (SELECT hash FROM ancestors))
               OR r.target_hash NOT IN (SELECT hash FROM waiting)
            FOR UPDATE OF r SKIP LOCKED
        )
    )
    INSERT INTO native_transfer_result_aliases (result_id, call_id)
    SELECT result, call FROM pairs WHERE matched ON CONFLICT DO NOTHING";

pub(super) async fn merge_aliases(db: &mut PgConnection, hash: &str) -> Result<()> {
    // PostgreSQL can overestimate the size of the candidate set and spend
    // longer compiling this statement than executing it on small merges.
    let jit: String = sqlx::query_scalar("SELECT current_setting('jit')")
        .fetch_one(&mut *db)
        .await?;
    if jit == "on" {
        sqlx::query("SELECT set_config('jit','off',true)")
            .execute(&mut *db)
            .await?;
    }
    let result = sqlx::query(MERGE_ALIASES)
        .bind(hash)
        .execute(&mut *db)
        .await;
    if jit == "on" {
        // A failed merge leaves the transaction aborted; its rollback resets the
        // local setting. Do not mask the original error with a restore failure.
        let _ = sqlx::query("SELECT set_config('jit','on',true)")
            .execute(&mut *db)
            .await;
    }
    result?;
    Ok(())
}
