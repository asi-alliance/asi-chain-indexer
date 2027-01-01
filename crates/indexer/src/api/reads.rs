use super::{ApiError, CacheKey, HttpResult, Shared};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Default, Deserialize)]
pub(super) struct Params {
    page: Option<String>,
    limit: Option<String>,
    q: Option<String>,
    deployer: Option<String>,
    errored: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

#[derive(Clone, Copy)]
struct Page {
    number: i64,
    size: i64,
    offset: i64,
}
impl Page {
    fn response(self, name: &str, total: i64, mut rows: Value) -> Value {
        safe_integers(&mut rows);
        let pages = total / self.size + i64::from(total % self.size != 0);
        json!({
            (name): rows,
            "pagination": {"page": self.number, "limit": self.size, "total": total, "pages": pages}
        })
    }
}
impl Params {
    fn page(&self) -> Result<Page, ApiError> {
        let bad_page = || ApiError(StatusCode::BAD_REQUEST, "Invalid pagination");
        let parse = |value: &str| value.trim().parse::<i64>().map_err(|_| bad_page());
        let number = parse(self.page.as_deref().unwrap_or("1"))?;
        let size = parse(self.limit.as_deref().unwrap_or("20"))?.min(100);
        if number < 1 || size < 1 {
            return Err(bad_page());
        }
        Ok(Page {
            number,
            size,
            offset: (number - 1).checked_mul(size).ok_or_else(bad_page)?,
        })
    }
    fn term(&self) -> Result<&str, ApiError> {
        self.q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(ApiError(StatusCode::BAD_REQUEST, "Search term required"))
    }
}

// PostgreSQL returns NUMERIC fields as text in the projections below. Apply
// the same safe integer rule as the Python API to the remaining bigint fields.
fn safe_integers(value: &mut Value) {
    const LIMIT: i64 = (1_i64 << 53) - 1;
    match value {
        Value::Array(values) => values.iter_mut().for_each(safe_integers),
        Value::Object(object) => object.values_mut().for_each(safe_integers),
        Value::Number(n)
            if n.as_i64().is_some_and(|x| !(-LIMIT..=LIMIT).contains(&x))
                || n.as_u64().is_some_and(|x| x > LIMIT as u64) =>
        {
            *value = Value::String(n.to_string())
        }
        _ => (),
    }
}

const BLOCKS: &str =
    "SELECT block_number,block_hash,timestamp,proposer,deployment_count FROM blocks";
const DEPLOYS: &str = "SELECT deploy_id,deployer,timestamp,block_number,errored,error_message,block_hash FROM deployments";
const ADDRESS_TRANSFERS: &str = "
    SELECT id, deploy_id, block_number, from_address, to_address,
           amount_dust::text, amount_asi::text, token_decimals, status, created_at
    FROM transfers WHERE from_address=$1 OR to_address=$1";

struct Listing<'a> {
    name: &'static str,
    select: &'static str,
    filter: &'static str,
    order: &'static str,
    json_row: &'static str,
    args: Vec<Option<&'a str>>,
}
impl Listing<'_> {
    async fn load(&self, app: &Shared, page: Page) -> Result<Value, ApiError> {
        // Both page and count read one snapshot. All SQL fragments are static
        // endpoint definitions; caller values are bound separately.
        let sql = format!(
            "WITH matched AS NOT MATERIALIZED ({} {}) SELECT
            (SELECT count(*) FROM matched),
            COALESCE((SELECT jsonb_agg({}) FROM
                (SELECT * FROM matched ORDER BY {} LIMIT ${} OFFSET ${}) p),'[]'::jsonb)",
            self.select,
            self.filter,
            self.json_row,
            self.order,
            self.args.len() + 1,
            self.args.len() + 2
        );
        let mut query = sqlx::query_as::<_, (i64, Value)>(&sql);
        for value in &self.args {
            query = query.bind(*value);
        }
        let (total, rows) = query
            .bind(page.size)
            .bind(page.offset)
            .fetch_one(&app.db)
            .await?;
        Ok(page.response(self.name, total, rows))
    }
}

fn block_listing() -> Listing<'static> {
    Listing {
        name: "blocks",
        select: BLOCKS,
        filter: "",
        order: "block_number DESC, block_hash",
        json_row: "to_jsonb(p)",
        args: vec![],
    }
}
pub(super) async fn blocks(State(s): State<Shared>, Query(q): Query<Params>) -> HttpResult {
    Ok(Json(block_listing().load(&s, q.page()?).await?).into_response())
}
pub(super) async fn search_blocks(State(s): State<Shared>, Query(q): Query<Params>) -> HttpResult {
    let term = q.term()?;
    let pattern = format!("{term}%");
    let list = Listing {
        filter: "WHERE block_hash LIKE $1",
        args: vec![Some(&pattern)],
        ..block_listing()
    };
    let mut value = list.load(&s, q.page()?).await?;
    value["search_term"] = json!(term);
    Ok(Json(value).into_response())
}
pub(super) async fn block(State(s): State<Shared>, Path(number): Path<String>) -> HttpResult {
    let height = number
        .parse::<i64>()
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "Invalid block number"))?;
    let sql = "SELECT to_jsonb(b) || jsonb_build_object(
            'fault_tolerance', b.fault_tolerance::text,
            'bonds_map', b.bonds_map::text, 'justifications', b.justifications::text,
            'deployments', COALESCE((
                SELECT jsonb_agg(to_jsonb(d) ORDER BY d.timestamp, d.deploy_id)
                FROM (SELECT deploy_id, deployer, timestamp, errored, error_message
                      FROM deployments WHERE block_hash=b.block_hash) d
            ), '[]'::jsonb),
            'bonds', COALESCE((
                SELECT jsonb_agg(to_jsonb(v) ORDER BY v.validator_public_key)
                FROM (SELECT vb.validator_public_key, vb.stake::text, vb.token_decimals, validators.name
                      FROM validator_bonds vb JOIN validators ON validators.public_key=vb.validator_public_key
                      WHERE vb.block_hash=b.block_hash) v
            ), '[]'::jsonb)
        ) FROM (SELECT * FROM blocks WHERE block_number=$1 ORDER BY block_hash LIMIT 1) b";
    let mut value = sqlx::query_scalar(sql)
        .bind(height)
        .fetch_optional(&s.db)
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "Block not found"))?;
    safe_integers(&mut value);
    Ok(Json(value).into_response())
}
pub(super) async fn deployments(State(s): State<Shared>, Query(q): Query<Params>) -> HttpResult {
    let deployer = q.deployer.as_deref().filter(|v| !v.is_empty());
    let errored = q.errored.as_deref().map(|v| {
        if v.eq_ignore_ascii_case("true") {
            "true"
        } else {
            "false"
        }
    });
    let list = Listing {
        name: "deployments",
        select: DEPLOYS,
        filter: "WHERE ($1::text IS NULL OR deployer=$1) AND ($2::text IS NULL OR errored=($2::text)::bool)",
        order: "timestamp DESC,deploy_id",
        json_row: "to_jsonb(p)",
        args: vec![deployer, errored],
    };
    Ok(Json(list.load(&s, q.page()?).await?).into_response())
}
pub(super) async fn search_deployments(
    State(s): State<Shared>,
    Query(q): Query<Params>,
) -> HttpResult {
    let term = q.term()?;
    let pattern = format!("%{term}%");
    let list = Listing {
        name: "deployments",
        select: "SELECT * FROM deployments",
        filter: "WHERE deploy_id LIKE $1 OR deployer LIKE $1",
        order: "timestamp DESC,deploy_id",
        json_row: "to_jsonb(p) || jsonb_build_object('phlo_price',p.phlo_price::text)",
        args: vec![Some(&pattern)],
    };
    let mut value = list.load(&s, q.page()?).await?;
    value["search_term"] = json!(term);
    Ok(Json(value).into_response())
}
pub(super) async fn deployment(State(s): State<Shared>, Path(id): Path<String>) -> HttpResult {
    let sql = "SELECT to_jsonb(d) || jsonb_build_object(
            'phlo_price', d.phlo_price::text,
            'transfers', COALESCE((
                SELECT jsonb_agg(to_jsonb(t) || jsonb_build_object(
                    'amount_dust', t.amount_dust::text, 'amount_asi', t.amount_asi::text
                ) ORDER BY t.id)
                FROM transfers t WHERE t.deploy_id=d.deploy_id
            ), '[]'::jsonb)
        ) FROM deployments d WHERE d.deploy_id=$1";
    let mut value = sqlx::query_scalar(sql)
        .bind(id)
        .fetch_optional(&s.db)
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "Deployment not found"))?;
    safe_integers(&mut value);
    Ok(Json(value).into_response())
}
pub(super) async fn pending_height(
    State(s): State<Shared>,
    axum::Extension(diagnostics): axum::Extension<crate::pending::Diagnostics>,
    Path(sig): Path<String>,
) -> HttpResult {
    let response = match diagnostics.lookup(&s.db, &sig).await? {
        Some(mut value) => {
            safe_integers(&mut value);
            Json(value).into_response()
        }
        None => ApiError(StatusCode::NOT_FOUND, "Pending deploy not found").into_response(),
    };
    Ok(([(axum::http::header::CACHE_CONTROL, "no-store")], response).into_response())
}
async fn transfer_page(
    db: &sqlx::PgPool,
    page: Page,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(i64, Value), sqlx::Error> {
    let filter = match (from, to) {
        (None, None) => "",
        (Some(_), None) => " AND t.from_address=$3",
        (None, Some(_)) => " AND t.to_address=$3",
        (Some(_), Some(_)) => " AND t.from_address=$3 AND t.to_address=$4",
    };
    // The deploy_id FK guarantees one deployment per non-null reference.
    // Only the page needs that join. Sort narrow keys, then fetch the full
    // rows by primary key and restore their order inside the aggregate.
    let sql = format!(
        "WITH page AS (
            SELECT t.id, d.timestamp FROM deployments d JOIN transfers t USING (deploy_id)
            WHERE t.deploy_id IS NOT NULL{filter}
            ORDER BY d.timestamp DESC, t.id DESC LIMIT $1 OFFSET $2
        ) SELECT
            (SELECT count(*) FROM transfers t WHERE t.deploy_id IS NOT NULL{filter}),
            COALESCE((SELECT jsonb_agg(to_jsonb(p) ORDER BY p.timestamp DESC, p.id DESC)
                FROM (SELECT t.id, t.deploy_id, t.block_number, t.from_address, t.to_address,
                             t.amount_dust::text, t.amount_asi::text, t.token_decimals,
                             t.status, t.created_at, d.timestamp
                      FROM page d JOIN transfers t USING (id)) p), '[]'::jsonb)"
    );
    let mut query = sqlx::query_as(&sql).bind(page.size).bind(page.offset);
    for address in [from, to].into_iter().flatten() {
        query = query.bind(address);
    }
    query.fetch_one(db).await
}

pub(super) async fn transfers(State(s): State<Shared>, Query(q): Query<Params>) -> HttpResult {
    let page = q.page()?;
    let from = q.from.filter(|v| !v.is_empty());
    let to = q.to.filter(|v| !v.is_empty());
    let key = CacheKey::Transfers(page.number, page.size, from.clone(), to.clone());
    let value = s
        .cached(key, async {
            let (total, rows) = transfer_page(&s.db, page, from.as_deref(), to.as_deref()).await?;
            Ok(page.response("transfers", total, rows))
        })
        .await?;
    Ok(Json(&*value).into_response())
}
pub(super) async fn address_transfers(
    State(s): State<Shared>,
    Path(address): Path<String>,
    Query(q): Query<Params>,
) -> HttpResult {
    let page = q.page()?;
    let key = CacheKey::Address(address.clone(), page.number, page.size);
    let value = s
        .cached(key, async {
            let list = Listing {
                name: "transfers",
                select: ADDRESS_TRANSFERS,
                filter: "",
                order: "block_number DESC,id DESC",
                json_row: "to_jsonb(p)",
                args: vec![Some(&address)],
            };
            let mut value = list.load(&s, page).await?;
            value["address"] = json!(address);
            Ok(value)
        })
        .await?;
    Ok(Json(&*value).into_response())
}
pub(super) async fn validators(State(s): State<Shared>) -> HttpResult {
    let sql = "SELECT to_jsonb(v) || jsonb_build_object('total_stake', v.total_stake::text)
               FROM validators v ORDER BY total_stake DESC, public_key";
    let mut values = sqlx::query_scalar(sql).fetch_all(&s.db).await?;
    values.iter_mut().for_each(safe_integers);
    Ok(Json(json!({"validators":values})).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a local PostgreSQL role with CREATEDB"]
    async fn transfer_pages_match_the_joined_listing() -> anyhow::Result<()> {
        crate::storage::tests::with_database(async |pool| {
            crate::migrate::migrator().run(pool).await?;
            // The newest deployment has no transfers. Three transfers share
            // a deployment timestamp across a page boundary, in two deploys.
            sqlx::raw_sql(
                "INSERT INTO blocks (block_hash, block_number, timestamp, proposer, finalization_status)
                 VALUES ('b', 1, 1000, 'validator', 'finalized');
                 INSERT INTO deployments (deploy_id, block_hash, block_number, deployer,
                                          deployer_address, term, timestamp, sig)
                 SELECT id, 'b', 1, 'sender', 'addr', 'Nil', ts, id
                 FROM (VALUES ('old', 10), ('multi', 20), ('peer', 20), ('empty', 30)) d(id, ts);
                 INSERT INTO transfers (id, deploy_id, block_hash, block_number, from_address,
                                        to_address, amount_dust, amount_asi, timestamp, event_index, status)
                 VALUES (1, 'multi', 'b', 1, 'a', 'x', 1, 0.00000001, 500, 0, 'success'),
                        (2, 'peer',  'b', 1, 'b', 'x', 2, 0.00000002, 400, 0, 'unverified'),
                        (3, 'multi', 'b', 1, 'a', 'y', 3, 0.00000003, 300, 1, 'success'),
                        (4, 'old',   'b', 1, 'a', 'x', 4, 0.00000004, 600, 0, 'success');",
            )
            .execute(pool)
            .await?;
            let original = "WITH matched AS NOT MATERIALIZED (
                SELECT t.id, t.deploy_id, t.block_number, t.from_address, t.to_address,
                       t.amount_dust::text, t.amount_asi::text, t.token_decimals,
                       t.status, t.created_at, d.timestamp
                FROM transfers t JOIN deployments d USING (deploy_id)
                WHERE ($1::text IS NULL OR t.from_address=$1) AND ($2::text IS NULL OR t.to_address=$2)
            ) SELECT (SELECT count(*) FROM matched),
                COALESCE((SELECT jsonb_agg(to_jsonb(p)) FROM
                    (SELECT * FROM matched ORDER BY timestamp DESC, id DESC LIMIT $3 OFFSET $4) p),
                    '[]'::jsonb)";
            for (from, to) in [
                (None, None),
                (Some("a"), None),
                (None, Some("x")),
                (Some("a"), Some("x")),
                (Some("missing"), None),
            ] {
                for number in [1, 2, 3, 200_001] {
                    let page = Page {
                        number,
                        size: 2,
                        offset: (number - 1) * 2,
                    };
                    let expected: (i64, Value) = sqlx::query_as(original)
                        .bind(from)
                        .bind(to)
                        .bind(page.size)
                        .bind(page.offset)
                        .fetch_one(pool)
                        .await?;
                    let actual = transfer_page(pool, page, from, to).await?;
                    anyhow::ensure!(actual == expected, "{from:?} {to:?} page {number}: {actual:?}");
                }
            }
            Ok(())
        })
        .await
    }

    #[test]
    fn exact_serialization() {
        let mut v = json!({"ok":true,"small":9007199254740991i64,"big":9007199254740992i64,"negative":[-9007199254740992i64],"amount_dust":"99999999999999999999999999999999"});
        safe_integers(&mut v);
        assert_eq!(
            v,
            json!({"ok":true,"small":9007199254740991i64,"big":"9007199254740992","negative":["-9007199254740992"],"amount_dust":"99999999999999999999999999999999"})
        );
    }
    #[test]
    fn bounded_page() {
        let q = Params {
            limit: Some("500".into()),
            page: Some("3".into()),
            ..Default::default()
        };
        assert_eq!(q.page().unwrap().offset, 200);
        assert!(
            Params {
                page: Some(i64::MAX.to_string()),
                ..Default::default()
            }
            .page()
            .is_err()
        );
        assert!(
            Params {
                limit: Some("0".into()),
                ..Default::default()
            }
            .page()
            .is_err()
        );
    }
}
