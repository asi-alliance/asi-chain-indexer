use super::*;
use crate::migrate;
use std::{collections::VecDeque, time::Duration};

// A linear prefix, siblings, a merge, and a shortcut past the merge.
const DAG: &[(&str, i64, &[&str])] = &[
    ("root", 0, &[]),
    ("one", 1, &["root"]),
    ("two", 2, &["one"]),
    ("a", 3, &["two"]),
    ("b", 3, &["two"]),
    ("merge", 4, &["a", "b"]),
    ("tip", 5, &["merge", "a"]),
];

type Row = (String, i64, i32);

fn reference(start: &str, descendants: bool) -> Vec<Row> {
    let mut edges = HashMap::<_, Vec<_>>::new();
    for &(child, _, parents) in DAG {
        for &parent in parents {
            let (from, to) = if descendants {
                (parent, child)
            } else {
                (child, parent)
            };
            edges.entry(from).or_default().push(to);
        }
    }
    let mut queue = VecDeque::from([start]);
    let mut depths = HashMap::from([(start, 0)]);
    while let Some(hash) = queue.pop_front() {
        let next = depths[hash] + 1;
        for &neighbor in edges.get(hash).into_iter().flatten() {
            depths.entry(neighbor).or_insert_with(|| {
                queue.push_back(neighbor);
                next
            });
        }
    }
    let mut rows = Vec::new();
    for &(hash, number, _) in DAG {
        if hash != start
            && let Some(&depth) = depths.get(hash)
        {
            rows.push((hash.to_owned(), number, depth));
        }
    }
    rows.sort();
    rows
}

async fn check_dag(pool: &PgPool, upgrade: bool) -> Result<()> {
    if upgrade {
        migrate::migrator_through(migrate::BLOCK_DEPLOYMENT_COUNTS_VERSION)
            .run(pool)
            .await?;
    } else {
        migrate::migrator().run(pool).await?;
    }
    let store = Store::new(pool.clone(), 18, 0, Arc::default()).with_transfer_extraction(false);
    for &(hash, height, parents) in DAG {
        let body = block(hash, height, parents, vec![]);
        store.index_block(&body, None, &HashSet::new()).await?;
    }
    if upgrade {
        migrate::migrator().run(pool).await?;
    }

    let mut reader = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *reader)
        .await?;
    for start in DAG.iter().map(|row| row.0).chain(["unknown"]) {
        for (descendants, query) in [
            (false, "SELECT * FROM get_block_ancestors($1) ORDER BY 1"),
            (true, "SELECT * FROM get_block_descendants($1) ORDER BY 1"),
        ] {
            let actual: Vec<Row> = sqlx::query_as(query)
                .bind(start)
                .fetch_all(&mut *reader)
                .await?;
            let expected = reference(start, descendants);
            ensure!(
                actual == expected,
                "{query} from {start}: expected {expected:?}, got {actual:?}"
            );
        }
    }

    // Keep the traversal snapshot open while another connection commits a block.
    tokio::time::timeout(Duration::from_secs(5), async {
        let body = block("new", 6, &["tip"], vec![]);
        store.index_block(&body, None, &HashSet::new()).await?;
        store.advance_cursor(6).await?;
        ensure!(store.cursor().await? == Some(6));
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("writer blocked by traversal")??;
    let query = "SELECT * FROM get_block_descendants('tip')";
    ensure!(
        sqlx::query(query)
            .fetch_optional(&mut *reader)
            .await?
            .is_none()
    );
    reader.commit().await?;
    let rows: Vec<Row> = sqlx::query_as(query).fetch_all(pool).await?;
    ensure!(rows == [("new".to_owned(), 6, 1)], "{rows:?}");
    Ok(())
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn fresh_traversal_matches_breadth_first_search() -> Result<()> {
    with_database(async |pool| check_dag(pool, false).await).await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn upgraded_traversal_matches_breadth_first_search() -> Result<()> {
    with_database(async |pool| check_dag(pool, true).await).await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL role with CREATEDB"]
async fn traversal_handles_collisions_cycles_and_budget_exhaustion() -> Result<()> {
    with_database(async |pool| {
        migrate::migrator().run(pool).await?;
        // More possible hashes than buckets guarantees a collision.
        let (a, b): (String, String) = sqlx::query_as(
            "SELECT min(i::text), max(i::text) FROM generate_series(1, 65537) i
             GROUP BY hashtext(i::text) & 65535 HAVING count(*) > 1 LIMIT 1",
        )
        .fetch_one(pool)
        .await?;
        sqlx::query(
            "INSERT INTO blocks (block_hash, block_number, timestamp, proposer, finalization_status)
             VALUES ('tip', 2, 1, 'v', 'finalized'), ($1, 1, 1, 'v', 'finalized'),
                    ($2, 1, 1, 'v', 'finalized')",
        )
        .bind(&a)
        .bind(&b)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO block_parents (block_hash, parent_hash, parent_index)
             VALUES ('tip', $1, 0), ('tip', $2, 1), ($1, 'tip', 0)",
        )
        .bind(&a)
        .bind(&b)
        .execute(pool)
        .await?;
        let rows: Vec<Row> = sqlx::query_as("SELECT * FROM get_block_ancestors('tip') ORDER BY 1")
            .fetch_all(pool)
            .await?;
        ensure!(rows == [(a, 1, 1), (b, 1, 1)], "{rows:?}");

        // Unindexed parent hashes still cost work and count against the budget.
        sqlx::query(
            "INSERT INTO block_parents (block_hash, parent_hash, parent_index)
             SELECT 'tip', 'missing-' || i, i + 1 FROM generate_series(1, 99999) i",
        )
        .execute(pool)
        .await?;
        let error = sqlx::query("SELECT * FROM get_block_ancestors('tip') LIMIT 1")
            .fetch_all(pool)
            .await
            .err()
            .context("budget exhaustion returned partial history")?;
        let code = error.as_database_error().and_then(|e| e.code());
        ensure!(code.as_deref() == Some("54000"), "{error}");
        Ok(())
    })
    .await
}
