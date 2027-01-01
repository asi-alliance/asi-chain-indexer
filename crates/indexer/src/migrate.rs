//! Schema migrations: one baseline plus forward-only revisions.
//!
//! The runner is sqlx's migrator. Migrations are embedded in the binary, tracked
//! in `public._sqlx_migrations` with a SHA-384 checksum, and applied inside
//! transactions under an advisory lock.

use crate::{config, schema};
use anyhow::{Context, Result, anyhow, ensure};
use sqlx::{Connection, Executor, PgConnection};
use sqlx_core::migrate::{MigrateError, Migration, MigrationType, Migrator};
use std::borrow::Cow;
use std::collections::BTreeMap;

const BASELINE_SQL: &str = include_str!("../../../migrations/20261212000000_baseline.sql");
const METRICS_SQL: &str =
    include_str!("../../../migrations/20261212120000_optimize_network_metrics_refresh.sql");
const METRICS_TAIL_SQL: &str =
    include_str!("../../../migrations/20261215010000_fix_network_metrics_tail.sql");
const METRICS_LOOKBACK_SQL: &str =
    include_str!("../../../migrations/20261226222400_restore_network_metrics_lookback.sql");

/// The schema level every released database starts from.
pub const BASELINE_VERSION: i64 = 20_261_212_000_000;
/// Single-pass network metrics rollup refresh.
pub const METRICS_VERSION: i64 = 20_261_212_120_000;
/// Recompute the trailing network metrics bucket on each refresh.
pub const METRICS_TAIL_VERSION: i64 = 20_261_215_010_000;
/// Restore missing buckets across the entire network metrics lookback.
pub const METRICS_LOOKBACK_VERSION: i64 = 20_261_226_222_400;
/// Persist the handoff from the ordered writer to transfer workers.
pub const TRANSFER_REPLAY_VERSION: i64 = 20_261_227_010_000;
/// Count deployments assigned to each block hash, including after reassignment.
pub const BLOCK_DEPLOYMENT_COUNTS_VERSION: i64 = 20_261_230_160_800;
/// Bound the two Hasura block traversals and visit each block hash once.
pub const BLOCK_TRAVERSAL_VERSION: i64 = 20_270_101_180_000;
/// Track repeated transfer deploys and reuse ancestry at later merges.
pub const TRANSFER_ALIASES_VERSION: i64 = 20_270_101_210_033;
pub const BATCH_DEPLOYMENT_COUNTS_VERSION: i64 = 20_270_101_210_035;
pub const INDEX_READY_REPLAYS_VERSION: i64 = 20_270_101_210_036;

/// One baseline plus forward revisions. The list is explicit so the binary
/// embeds exactly what it ships without pulling the sqlx macro stack.
/// sqlx has no stable constructor for an embedded source, so this initializes
/// the same fields as `sqlx::migrate!`.
pub(crate) fn migrator() -> Migrator {
    Migrator {
        migrations: Cow::Owned(vec![
            Migration::new(
                BASELINE_VERSION,
                Cow::Borrowed("baseline"),
                MigrationType::Simple,
                Cow::Borrowed(BASELINE_SQL),
                false,
            ),
            Migration::new(
                METRICS_VERSION,
                Cow::Borrowed("optimize network metrics refresh"),
                MigrationType::Simple,
                Cow::Borrowed(METRICS_SQL),
                false,
            ),
            Migration::new(
                METRICS_TAIL_VERSION,
                Cow::Borrowed("fix network metrics tail"),
                MigrationType::Simple,
                Cow::Borrowed(METRICS_TAIL_SQL),
                false,
            ),
            Migration::new(
                METRICS_LOOKBACK_VERSION,
                Cow::Borrowed("restore network metrics lookback"),
                MigrationType::Simple,
                Cow::Borrowed(METRICS_LOOKBACK_SQL),
                false,
            ),
            Migration::new(
                TRANSFER_REPLAY_VERSION,
                Cow::Borrowed("transfer replay jobs"),
                MigrationType::Simple,
                Cow::Borrowed(include_str!(
                    "../../../migrations/20261227010000_transfer_replay_jobs.sql"
                )),
                false,
            ),
            Migration::new(
                BLOCK_DEPLOYMENT_COUNTS_VERSION,
                Cow::Borrowed("fix block deployment counts"),
                MigrationType::Simple,
                Cow::Borrowed(include_str!(
                    "../../../migrations/20261230160800_fix_block_deployment_counts.sql"
                )),
                false,
            ),
            Migration::new(
                BLOCK_TRAVERSAL_VERSION,
                Cow::Borrowed("bound block traversal"),
                MigrationType::Simple,
                Cow::Borrowed(include_str!(
                    "../../../migrations/20270101180000_bound_block_traversal.sql"
                )),
                false,
            ),
            Migration::new(
                TRANSFER_ALIASES_VERSION,
                Cow::Borrowed("index transfer aliases"),
                MigrationType::Simple,
                Cow::Borrowed(include_str!(
                    "../../../migrations/20270101210033_index_transfer_aliases.sql"
                )),
                false,
            ),
            Migration::new(
                BATCH_DEPLOYMENT_COUNTS_VERSION,
                Cow::Borrowed("batch deployment counts"),
                MigrationType::Simple,
                Cow::Borrowed(include_str!(
                    "../../../migrations/20270101210035_batch_deployment_counts.sql"
                )),
                false,
            ),
            Migration::new(
                INDEX_READY_REPLAYS_VERSION,
                Cow::Borrowed("index ready replays"),
                MigrationType::Simple,
                Cow::Borrowed(include_str!(
                    "../../../migrations/20270101210036_index_ready_replays.sql"
                )),
                false,
            ),
        ]),
        ignore_missing: false,
        locking: true,
        no_tx: false,
    }
}

#[cfg(test)]
pub(crate) fn migrator_through(version: i64) -> Migrator {
    let mut runner = migrator();
    runner.migrations.to_mut().retain(|m| m.version <= version);
    runner
}

/// Separate from the writer lock at `(14852, 703)`.
const MIGRATION_LOCK: (i32, i32) = (14852, 704);
const TRACKING_TABLE: &str = "public._sqlx_migrations";
const PROFILE: &str = include_str!("../fixtures/schema-baseline.json");
const CREATE_TRACKING: &str = r#"
CREATE TABLE IF NOT EXISTS public._sqlx_migrations (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMPTZ NOT NULL DEFAULT now(),
    success BOOLEAN NOT NULL,
    checksum BYTEA NOT NULL,
    execution_time BIGINT NOT NULL
)
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Status,
    Upgrade,
    Baseline,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub current: Option<i64>,
    pub pending: Vec<i64>,
    pub missing: Vec<i64>,
    pub modified: Vec<i64>,
    pub dirty: Vec<i64>,
}

pub async fn run(action: Action) -> Result<()> {
    let mut connection = connect().await?;
    let result = match action {
        Action::Status => status(&mut connection).await.map(|status| report(&status)),
        Action::Upgrade => upgrade(&mut connection).await,
        Action::Baseline => baseline(&mut connection).await,
    };
    let _ = sqlx::query("SELECT pg_advisory_unlock($1, $2)")
        .bind(MIGRATION_LOCK.0)
        .bind(MIGRATION_LOCK.1)
        .execute(&mut connection)
        .await;
    result
}

async fn connect() -> Result<PgConnection> {
    let url = config::database_url()?;
    let mut connection = PgConnection::connect(&url)
        .await
        .context("could not connect to the migration database")?;
    prepare(&mut connection).await?;
    Ok(connection)
}

async fn prepare(connection: &mut PgConnection) -> Result<()> {
    connection
        .execute("SET search_path TO public, pg_catalog")
        .await
        .context("could not set the migration search path")?;
    connection
        .execute("SET lock_timeout TO '5s'")
        .await
        .context("could not set the migration lock timeout")?;
    let seconds = config::setting("MIGRATION_STATEMENT_TIMEOUT_SECONDS", 300u64)?;
    ensure!(
        (1..=86_400).contains(&seconds),
        "MIGRATION_STATEMENT_TIMEOUT_SECONDS must be between 1 and 86400"
    );
    connection
        .execute(format!("SET statement_timeout TO '{seconds}s'").as_str())
        .await
        .context("could not set the migration statement timeout")?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, $2)")
        .bind(MIGRATION_LOCK.0)
        .bind(MIGRATION_LOCK.1)
        .fetch_one(&mut *connection)
        .await
        .context("could not take the migration lock")?;
    ensure!(
        locked,
        "another migrate command holds the database migration lock"
    );
    Ok(())
}

pub async fn status(connection: &mut PgConnection) -> Result<Status> {
    let migrator = migrator();
    if !tracking_exists(connection).await? {
        return Ok(Status {
            current: None,
            pending: migrator
                .migrations
                .iter()
                .map(|migration| migration.version)
                .collect(),
            modified: Vec::new(),
            missing: Vec::new(),
            dirty: Vec::new(),
        });
    }
    let applied: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
        "SELECT version, success, checksum FROM public._sqlx_migrations ORDER BY version",
    )
    .fetch_all(&mut *connection)
    .await
    .context("could not read public._sqlx_migrations")?;
    let mut status = Status::default();
    for (version, success, checksum) in &applied {
        status.current = Some(status.current.map_or(*version, |v: i64| v.max(*version)));
        if !success {
            status.dirty.push(*version);
        }
        match migrator
            .migrations
            .iter()
            .find(|migration| migration.version == *version)
        {
            Some(migration) if migration.checksum.as_ref() != checksum.as_slice() => {
                status.modified.push(*version)
            }
            None => status.missing.push(*version),
            _ => {}
        }
    }
    status.pending = migrator
        .migrations
        .iter()
        .map(|migration| migration.version)
        .filter(|version| !applied.iter().any(|(applied, _, _)| applied == version))
        .collect();
    Ok(status)
}

fn report(status: &Status) {
    match status.current {
        Some(version) => println!("current: {version}"),
        None => println!("current: unversioned"),
    }
    if status.pending.is_empty() {
        println!("pending: none");
    } else {
        println!("pending: {}", list(&status.pending));
    }
    if !status.modified.is_empty() {
        println!("modified: {}", list(&status.modified));
    }
    if !status.missing.is_empty() {
        println!("missing: {}", list(&status.missing));
    }
    if !status.dirty.is_empty() {
        println!("dirty: {}", list(&status.dirty));
    }
}

async fn upgrade(connection: &mut PgConnection) -> Result<()> {
    guard_untracked_schema(connection).await?;
    let before = applied_count(connection).await?;
    migrator()
        .run(&mut *connection)
        .await
        .map_err(migration_error)?;
    let after = applied_count(connection).await?;
    println!("applied: {}", after.saturating_sub(before));
    Ok(())
}

/// Record an already provisioned schema as the baseline without replaying SQL.
async fn baseline(connection: &mut PgConnection) -> Result<()> {
    let applied = applied_count(connection).await?;
    ensure!(
        applied == 0,
        "database already has applied migrations; use `migrate status` or `migrate upgrade`"
    );
    let expected: BTreeMap<String, String> =
        serde_json::from_str(PROFILE).context("the embedded baseline profile is invalid")?;
    let actual = schema::catalog(connection).await?;
    let mut mismatches: Vec<String> = expected
        .iter()
        .filter(|(key, value)| actual.get(*key) != Some(*value))
        .map(|(key, _)| key.clone())
        .chain(
            actual
                .keys()
                .filter(|key| !expected.contains_key(*key))
                .cloned(),
        )
        .collect();
    mismatches.sort();
    mismatches.dedup();
    ensure!(
        mismatches.is_empty(),
        "schema does not match baseline {BASELINE_VERSION}: {}. Back up the database, stop writers and compare it with migrations/README.md",
        mismatches
            .iter()
            .take(8)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    );
    let migration = baseline_migration()?;
    let mut transaction = connection
        .begin()
        .await
        .context("could not start the baseline transaction")?;
    sqlx::query(CREATE_TRACKING)
        .execute(&mut *transaction)
        .await
        .context("could not create public._sqlx_migrations")?;
    sqlx::query(
        "INSERT INTO public._sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES ($1, $2, TRUE, $3, 0)",
    )
    .bind(migration.version)
    .bind(migration.description.as_ref())
    .bind(migration.checksum.as_ref())
    .execute(&mut *transaction)
    .await
    .context("could not record the baseline")?;
    transaction
        .commit()
        .await
        .context("could not commit the baseline")?;
    println!("baseline: {BASELINE_VERSION} recorded; no SQL was replayed");
    Ok(())
}

fn baseline_migration() -> Result<Migration> {
    migrator()
        .migrations
        .iter()
        .find(|migration| migration.version == BASELINE_VERSION)
        .cloned()
        .context("the embedded baseline migration is missing")
}

async fn guard_untracked_schema(connection: &mut PgConnection) -> Result<()> {
    if applied_count(connection).await? > 0 {
        return Ok(());
    }
    let objects: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = 'public' AND c.relkind IN ('r', 'v', 'm', 'S', 'f', 'p')
              AND c.relname NOT IN ('alembic_version', '_sqlx_migrations')
        )",
    )
    .fetch_one(&mut *connection)
    .await
    .context("could not inspect the public schema")?;
    ensure!(
        !objects,
        "database contains public objects but has no tracked migrations; verify the schema and run `migrate baseline`"
    );
    Ok(())
}

async fn tracking_exists(connection: &mut PgConnection) -> Result<bool> {
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(TRACKING_TABLE)
        .fetch_one(&mut *connection)
        .await
        .context("could not inspect public._sqlx_migrations")
}

async fn applied_count(connection: &mut PgConnection) -> Result<i64> {
    if !tracking_exists(connection).await? {
        return Ok(0);
    }
    sqlx::query_scalar("SELECT count(*) FROM public._sqlx_migrations")
        .fetch_one(&mut *connection)
        .await
        .context("could not count applied migrations")
}

fn migration_error(error: MigrateError) -> anyhow::Error {
    match error {
        MigrateError::VersionMismatch(version) => anyhow!(
            "migration {version} was modified after it was applied; restore the released file or add a new migration"
        ),
        MigrateError::VersionMissing(version) => anyhow!(
            "migration {version} is recorded in the database but missing from this binary; deploy the matching release"
        ),
        MigrateError::Dirty(version) => anyhow!(
            "migration {version} is marked dirty; inspect public._sqlx_migrations before retrying"
        ),
        other => anyhow!("migration failed: {other}"),
    }
}

fn list(versions: &[i64]) -> String {
    versions
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
    use std::str::FromStr;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEST_DB: AtomicU64 = AtomicU64::new(0);

    async fn disposable() -> Result<(PgPool, String)> {
        let url = std::env::var("INDEXER_STORAGE_TEST_ADMIN_URL")?;
        let options = PgConnectOptions::from_str(&url)?;
        ensure!(
            matches!(options.get_host(), "127.0.0.1" | "localhost" | "::1")
                || options.get_host().starts_with('/'),
            "local test PostgreSQL required"
        );
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await?;
        let name = format!(
            "indexer_migrate_test_{}_{}_{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
            NEXT_TEST_DB.fetch_add(1, Ordering::Relaxed)
        );
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&admin)
            .await?;
        Ok((admin, name))
    }

    async fn connection(name: &str) -> Result<PgConnection> {
        let options =
            PgConnectOptions::from_str(&std::env::var("INDEXER_STORAGE_TEST_ADMIN_URL")?)?
                .database(name);
        let mut connection = PgConnection::connect_with(&options).await?;
        prepare(&mut connection).await?;
        Ok(connection)
    }

    async fn drop_database(admin: &PgPool, name: &str) {
        let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
            .execute(admin)
            .await;
    }

    async fn insert_metrics_row(
        connection: &mut PgConnection,
        prefix: &str,
        height: i64,
        timestamp: i64,
    ) -> Result<()> {
        let hash = format!("{prefix}-block-{height}");
        let deploy = format!("{prefix}-deploy-{height}");
        sqlx::query(
            "INSERT INTO public.blocks (block_hash, block_number, timestamp, proposer, finalization_status) \
             VALUES ($1, $2, $3, 'validator', 'finalized')",
        )
        .bind(&hash)
        .bind(height)
        .bind(timestamp)
        .execute(&mut *connection)
        .await?;
        sqlx::query(
            "INSERT INTO public.deployments (deploy_id, block_hash, block_number, deployer, \
             deployer_address, term, timestamp, sig) \
             VALUES ($1, $2, $3, 'deployer', 'deployer_address', 'Nil', $4, 'sig')",
        )
        .bind(&deploy)
        .bind(&hash)
        .bind(height)
        .bind(timestamp)
        .execute(&mut *connection)
        .await?;
        sqlx::query(
            "INSERT INTO public.transfers (deploy_id, block_hash, block_number, from_address, \
             to_address, amount_dust, amount_asi, timestamp) \
             VALUES ($1, $2, $3, 'from', 'to', 1::numeric, 0::numeric, $4)",
        )
        .bind(&deploy)
        .bind(&hash)
        .bind(height)
        .bind(timestamp)
        .execute(&mut *connection)
        .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn fresh_upgrade_is_idempotent_and_status_reports_it() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            upgrade(&mut connection).await?;
            let status = status(&mut connection).await?;
            ensure!(status.current == Some(INDEX_READY_REPLAYS_VERSION), "{status:?}");
            ensure!(status.pending.is_empty() && status.modified.is_empty());
            upgrade(&mut connection).await?;
            ensure!(applied_count(&mut connection).await? == 10);
            let function: Option<String> = sqlx::query_scalar(
                "SELECT to_regprocedure('public.refresh_network_metrics_buckets(integer,integer)')::text",
            )
            .fetch_one(&mut connection)
            .await?;
            ensure!(function.is_some(), "metrics refresh function missing");
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn baseline_catalog_matches_the_embedded_profile() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            migrator_through(BASELINE_VERSION)
                .run(&mut connection)
                .await?;
            ensure!(
                schema::catalog(&mut connection).await?
                    == serde_json::from_str::<BTreeMap<String, String>>(PROFILE)?
            );
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn upgrade_refuses_an_untracked_schema() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            sqlx::raw_sql(include_str!(
                "../../../migrations/20261212000000_baseline.sql"
            ))
            .execute(&mut connection)
            .await?;
            let error = upgrade(&mut connection).await.unwrap_err().to_string();
            ensure!(error.contains("migrate baseline"), "{error}");
            ensure!(!tracking_exists(&mut connection).await?);
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn baseline_stamps_an_existing_schema() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            sqlx::raw_sql(include_str!(
                "../../../migrations/20261212000000_baseline.sql"
            ))
            .execute(&mut connection)
            .await?;
            baseline(&mut connection).await?;
            let before = status(&mut connection).await?;
            ensure!(before.current == Some(BASELINE_VERSION), "{before:?}");
            ensure!(
                before.pending
                    == vec![
                        METRICS_VERSION,
                        METRICS_TAIL_VERSION,
                        METRICS_LOOKBACK_VERSION,
                        TRANSFER_REPLAY_VERSION,
                        BLOCK_DEPLOYMENT_COUNTS_VERSION,
                        BLOCK_TRAVERSAL_VERSION,
                        TRANSFER_ALIASES_VERSION,
                        BATCH_DEPLOYMENT_COUNTS_VERSION,
                        INDEX_READY_REPLAYS_VERSION
                    ],
                "{before:?}"
            );
            upgrade(&mut connection).await?;
            ensure!(applied_count(&mut connection).await? == 10);
            ensure!(status(&mut connection).await?.current == Some(INDEX_READY_REPLAYS_VERSION));
            baseline(&mut connection).await.unwrap_err();
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn baseline_accepts_a_legacy_alembic_version_table() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            sqlx::raw_sql(include_str!(
                "../../../migrations/20261212000000_baseline.sql"
            ))
            .execute(&mut connection)
            .await?;
            sqlx::raw_sql(
                "CREATE TABLE public.alembic_version(version_num varchar(32) PRIMARY KEY);
                 INSERT INTO public.alembic_version VALUES ('009');",
            )
            .execute(&mut connection)
            .await?;
            baseline(&mut connection).await?;
            ensure!(status(&mut connection).await?.current == Some(BASELINE_VERSION));
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn baseline_rejects_a_mismatched_schema() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            sqlx::raw_sql(include_str!(
                "../../../migrations/20261212000000_baseline.sql"
            ))
            .execute(&mut connection)
            .await?;
            sqlx::query("CREATE TABLE public.unexpected_table (id integer)")
                .execute(&mut connection)
                .await?;
            let error = baseline(&mut connection).await.unwrap_err().to_string();
            ensure!(error.contains("relation:unexpected_table"), "{error}");
            ensure!(!tracking_exists(&mut connection).await?);
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn a_modified_checksum_is_rejected() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            upgrade(&mut connection).await?;
            sqlx::query("UPDATE public._sqlx_migrations SET checksum = '\\x00'::bytea")
                .execute(&mut connection)
                .await?;
            let status = status(&mut connection).await?;
            ensure!(
                status.modified
                    == vec![
                        BASELINE_VERSION,
                        METRICS_VERSION,
                        METRICS_TAIL_VERSION,
                        METRICS_LOOKBACK_VERSION,
                        TRANSFER_REPLAY_VERSION,
                        BLOCK_DEPLOYMENT_COUNTS_VERSION,
                        BLOCK_TRAVERSAL_VERSION,
                        TRANSFER_ALIASES_VERSION,
                        BATCH_DEPLOYMENT_COUNTS_VERSION,
                        INDEX_READY_REPLAYS_VERSION
                    ],
                "{status:?}"
            );
            let error = upgrade(&mut connection).await.unwrap_err().to_string();
            ensure!(error.contains("modified after it was applied"), "{error}");
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn metrics_refresh_aggregates_and_is_idempotent() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            upgrade(&mut connection).await?;
            let base = chrono::Utc::now().timestamp_millis();
            for i in 0..3i64 {
                let hash = format!("metrics-block-{i}");
                let deploy = format!("metrics-deploy-{i}");
                let timestamp = base + i * 300_000;
                sqlx::query(
                    "INSERT INTO public.blocks (block_hash, block_number, timestamp, proposer, finalization_status) \
                     VALUES ($1, $2, $3, 'validator', 'finalized')",
                )
                .bind(&hash)
                .bind(i + 1)
                .bind(timestamp)
                .execute(&mut connection)
                .await?;
                sqlx::query(
                    "INSERT INTO public.deployments (deploy_id, block_hash, block_number, deployer, \
                     deployer_address, term, timestamp, sig) \
                     VALUES ($1, $2, $3, 'deployer', 'deployer_address', 'Nil', $4, 'sig')",
                )
                .bind(&deploy)
                .bind(&hash)
                .bind(i + 1)
                .bind(timestamp)
                .execute(&mut connection)
                .await?;
                sqlx::query(
                    "INSERT INTO public.transfers (deploy_id, block_hash, block_number, from_address, \
                     to_address, amount_dust, amount_asi, timestamp) \
                     VALUES ($1, $2, $3, 'from', 'to', 1::numeric, 0::numeric, $4)",
                )
                .bind(&deploy)
                .bind(&hash)
                .bind(i + 1)
                .bind(timestamp)
                .execute(&mut connection)
                .await?;
            }
            sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
                .execute(&mut connection)
                .await?;
            let sums: (i64, i64, i64) = sqlx::query_as(
                "SELECT count(*), COALESCE(sum(deployments_count), 0)::bigint, \
                 COALESCE(sum(transfers_count), 0)::bigint FROM public.network_metrics_buckets",
            )
            .fetch_one(&mut connection)
            .await?;
            ensure!(sums.0 > 0 && sums.1 == 3 && sums.2 == 3, "{sums:?}");
            sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
                .execute(&mut connection)
                .await?;
            let sums: (i64, i64, i64) = sqlx::query_as(
                "SELECT count(*), COALESCE(sum(deployments_count), 0)::bigint, \
                 COALESCE(sum(transfers_count), 0)::bigint FROM public.network_metrics_buckets",
            )
            .fetch_one(&mut connection)
            .await?;
            ensure!(sums.1 == 3 && sums.2 == 3, "{sums:?}");
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn upgrade_from_previous_metrics_version_fixes_tail_refresh() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            migrator_through(METRICS_VERSION)
                .run(&mut connection)
                .await?;
            ensure!(applied_count(&mut connection).await? == 2);
            let base = chrono::Utc::now().timestamp_millis();
            insert_metrics_row(&mut connection, "upgrade", 1, base).await?;
            sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
                .execute(&mut connection)
                .await?;
            insert_metrics_row(&mut connection, "upgrade", 2, base + 2_000).await?;
            sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
                .execute(&mut connection)
                .await?;
            let old_sum: (i64, i64) = sqlx::query_as(
                "SELECT COALESCE(sum(deployments_count), 0)::bigint, \
                 COALESCE(sum(transfers_count), 0)::bigint FROM public.network_metrics_buckets",
            )
            .fetch_one(&mut connection)
            .await?;
            ensure!(
                old_sum == (1, 1),
                "previous refresh should skip late rows: {old_sum:?}"
            );

            let pending = status(&mut connection).await?;
            ensure!(pending.current == Some(METRICS_VERSION), "{pending:?}");
            ensure!(
                pending.pending
                    == vec![
                        METRICS_TAIL_VERSION,
                        METRICS_LOOKBACK_VERSION,
                        TRANSFER_REPLAY_VERSION,
                        BLOCK_DEPLOYMENT_COUNTS_VERSION,
                        BLOCK_TRAVERSAL_VERSION,
                        TRANSFER_ALIASES_VERSION,
                        BATCH_DEPLOYMENT_COUNTS_VERSION,
                        INDEX_READY_REPLAYS_VERSION
                    ],
                "{pending:?}"
            );
            upgrade(&mut connection).await?;
            let after = status(&mut connection).await?;
            ensure!(
                after.current == Some(INDEX_READY_REPLAYS_VERSION),
                "{after:?}"
            );
            let unverified: String = sqlx::query_scalar(
                "SELECT value FROM indexer_state WHERE key='transfer_unverified_from'",
            )
            .fetch_one(&mut connection)
            .await?;
            ensure!(unverified == "0", "previous history must remain unverified");
            ensure!(applied_count(&mut connection).await? == 10);

            sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
                .execute(&mut connection)
                .await?;
            let new_sum: (i64, i64) = sqlx::query_as(
                "SELECT COALESCE(sum(deployments_count), 0)::bigint, \
                 COALESCE(sum(transfers_count), 0)::bigint FROM public.network_metrics_buckets",
            )
            .fetch_one(&mut connection)
            .await?;
            ensure!(
                new_sum == (2, 2),
                "fixed refresh must count late row: {new_sum:?}"
            );
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn upgrade_restores_missing_metrics_buckets_on_the_original_grid() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            migrator_through(METRICS_TAIL_VERSION).run(&mut connection).await?;
            let base = 1_735_689_600_000;
            let refresh = "SELECT public.refresh_network_metrics_buckets(1, 300)";
            insert_metrics_row(&mut connection, "gap", 1, base).await?;
            insert_metrics_row(&mut connection, "gap", 2, base + 600_000).await?;
            sqlx::query(refresh).execute(&mut connection).await?;

            // Only the newest bucket survives. A late row belongs to a lost bucket.
            let deleted = sqlx::query(
                "DELETE FROM public.network_metrics_buckets
                 WHERE bucket_start < (SELECT max(bucket_start) FROM public.network_metrics_buckets)",
            )
            .execute(&mut connection)
            .await?;
            ensure!(deleted.rows_affected() == 11);
            insert_metrics_row(&mut connection, "gap", 3, base + 500).await?;
            upgrade(&mut connection).await?;
            sqlx::query(refresh).execute(&mut connection).await?;

            type Bucket = (i64, i64, i64, i64);
            let grid = "SELECT (extract(epoch FROM bucket_start) * 1000)::bigint,
                               (extract(epoch FROM bucket_end) * 1000)::bigint,
                               deployments_count, transfers_count
                        FROM public.network_metrics_buckets ORDER BY bucket_start";
            let public_grid = "SELECT (extract(epoch FROM bucket_start) * 1000)::bigint,
                                      (extract(epoch FROM bucket_end) * 1000)::bigint,
                                      deployments_count, transfers_count
                               FROM public.get_network_metrics($1, $1 * 12) ORDER BY bucket_start";
            let start = base + 601_000 - 3_600_000;
            let bucket = |i: i64, count| {
                let begin = start + i * 300_000;
                (begin, begin + 300_000, count, count)
            };
            let mut expected = (0..12).map(|i| bucket(i, 0)).collect::<Vec<Bucket>>();
            expected[9] = bucket(9, 2);
            expected[11] = bucket(11, 1);
            let restored: Vec<Bucket> = sqlx::query_as(grid).fetch_all(&mut connection).await?;
            ensure!(restored == expected, "restored grid: {restored:?}");
            let public: Vec<Bucket> = sqlx::query_as(public_grid)
                .bind(1)
                .fetch_all(&mut connection)
                .await?;
            ensure!(public == expected, "public metrics: {public:?}");

            // Lose an interior bucket and move the window two seconds off the grid.
            sqlx::query("DELETE FROM public.network_metrics_buckets WHERE deployments_count = 2")
                .execute(&mut connection)
                .await?;
            insert_metrics_row(&mut connection, "gap", 4, base + 602_000).await?;
            // This row precedes the shifted boundary by one second but lies in bucket 0.
            insert_metrics_row(&mut connection, "gap", 5, start + 1_000).await?;
            sqlx::query(refresh).execute(&mut connection).await?;
            expected[0] = bucket(0, 1);
            expected.push(bucket(12, 1));
            let shifted: Vec<Bucket> = sqlx::query_as(grid).fetch_all(&mut connection).await?;
            ensure!(shifted == expected, "shifted grid: {shifted:?}");

            // The public window ends at the newest bucket end. Two hours include
            // all 13 buckets, including the first one that overlaps the lookback.
            let public: Vec<Bucket> = sqlx::query_as(public_grid)
                .bind(2)
                .fetch_all(&mut connection)
                .await?;
            ensure!(public.ends_with(&expected), "shifted public metrics: {public:?}");
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn metrics_refresh_recomputes_the_partial_tail_bucket() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            upgrade(&mut connection).await?;
            let base = chrono::Utc::now().timestamp_millis();

            insert_metrics_row(&mut connection, "tail", 1, base).await?;
            sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
                .execute(&mut connection)
                .await?;

            // The second row starts the next bucket while max(timestamp) is
            // still only two seconds into its 300-second window.
            insert_metrics_row(&mut connection, "tail", 2, base + 2_000).await?;
            sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
                .execute(&mut connection)
                .await?;

            // The third row lands in that already-materialized bucket. The old
            // refresh skipped it because max(bucket_end) was past max(timestamp).
            insert_metrics_row(&mut connection, "tail", 3, base + 62_000).await?;
            sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
                .execute(&mut connection)
                .await?;

            let tail: (i64, i64, f64) = sqlx::query_as(
                "SELECT deployments_count, transfers_count, avg_block_time_sec::double precision \
                 FROM public.network_metrics_buckets \
                 WHERE bucket_start <= to_timestamp($1::double precision / 1000.0) \
                   AND bucket_end > to_timestamp($1::double precision / 1000.0)",
            )
            .bind(base + 2_000)
            .fetch_one(&mut connection)
            .await?;
            ensure!(
                tail.0 == 2 && tail.1 == 2 && (tail.2 - 31.0).abs() < 1e-9,
                "trailing bucket must be recomputed: {tail:?}"
            );
            let sum: (i64, i64) = sqlx::query_as(
                "SELECT COALESCE(sum(deployments_count), 0)::bigint, \
                 COALESCE(sum(transfers_count), 0)::bigint FROM public.network_metrics_buckets",
            )
            .fetch_one(&mut connection)
            .await?;
            ensure!(sum == (3, 3), "all rows must be counted once: {sum:?}");
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn metrics_refresh_recounts_late_rows_in_older_buckets() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let mut connection = connection(&name).await?;
            upgrade(&mut connection).await?;
            let base = chrono::Utc::now().timestamp_millis();

            // Materialize buckets spanning several five-minute windows.
            insert_metrics_row(&mut connection, "late", 1, base).await?;
            insert_metrics_row(&mut connection, "late", 2, base + 620_000).await?;
            sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
                .execute(&mut connection)
                .await?;

            // A later insert carries an older timestamp, as when a DAG sibling
            // is ingested after newer heights. Its materialized bucket must be
            // recounted even though the trailing bucket is not affected.
            insert_metrics_row(&mut connection, "late", 3, base + 500).await?;
            sqlx::query("SELECT public.refresh_network_metrics_buckets(1, 300)")
                .execute(&mut connection)
                .await?;

            let older: (i64, i64) = sqlx::query_as(
                "SELECT deployments_count, transfers_count \
                 FROM public.network_metrics_buckets \
                 WHERE bucket_start <= to_timestamp($1::double precision / 1000.0) \
                   AND bucket_end > to_timestamp($1::double precision / 1000.0)",
            )
            .bind(base + 500)
            .fetch_one(&mut connection)
            .await?;
            ensure!(
                older == (2, 2),
                "late row must be counted in its older bucket: {older:?}"
            );
            let sum: (i64, i64) = sqlx::query_as(
                "SELECT COALESCE(sum(deployments_count), 0)::bigint, \
                 COALESCE(sum(transfers_count), 0)::bigint FROM public.network_metrics_buckets",
            )
            .fetch_one(&mut connection)
            .await?;
            ensure!(sum == (3, 3), "all rows must be counted once: {sum:?}");
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }

    #[tokio::test]
    #[ignore = "requires INDEXER_STORAGE_TEST_ADMIN_URL for a local PostgreSQL role with CREATEDB"]
    async fn concurrent_migrate_commands_are_rejected() -> Result<()> {
        let (admin, name) = disposable().await?;
        let run = async {
            let first = connection(&name).await?;
            let error = connection(&name).await.unwrap_err().to_string();
            ensure!(error.contains("migration lock"), "{error}");
            drop(first);
            Ok(())
        }
        .await;
        drop_database(&admin, &name).await;
        run
    }
}
