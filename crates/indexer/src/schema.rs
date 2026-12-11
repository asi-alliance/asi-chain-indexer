use anyhow::{Context, Result, ensure};
use sqlx::PgConnection;

// Check the writer's dependencies and the public peak-TPS contract in one
// catalog snapshot. Both the SQL bootstrap and Alembic produce these objects.
// Neither version markers nor unrelated additions determine compatibility.
const CHECK: &str = r#"
WITH relations(name, kind) AS (
    SELECT unnest(ARRAY['blocks','block_parents','block_validators','deployments','transfers',
        'pending_deploys','validators','validator_bonds','balance_states','epoch_transitions',
        'network_stats','indexer_state','native_transfer_calls','native_transfer_results',
        'native_transfer_result_aliases','block_heights','network_tps_seconds']), 'table'
    UNION ALL SELECT unnest(ARRAY['native_transfer_lifecycle','block_heights_view','network_peak_tps_view']), 'view'
), columns(rel, col, typ) AS (
    VALUES ('blocks','token_decimals','integer'), ('blocks','block_size','bigint'),
        ('deployments','deployment_action','text'), ('transfers','event_index','integer'),
        ('transfers','native_result_id','text'), ('transfers','token_decimals','integer'),
        ('network_tps_seconds','second_start','timestamp with time zone'),
        ('network_tps_seconds','deployments_count','bigint'),
        ('network_peak_tps_view','peak_tps','numeric'), ('network_peak_tps_view','deployments_count','bigint'),
        ('network_peak_tps_view','window_start','timestamp with time zone'),
        ('network_peak_tps_view','window_end','timestamp with time zone'),
        ('network_peak_tps_view','window_seconds','integer'), ('network_peak_tps_view','range_hours','integer')
), amounts(rel, col, integer_digits, fractional_digits) AS (
    VALUES ('transfers','amount_dust',78,0), ('transfers','amount_asi',78,77),
        ('deployments','phlo_price',78,0), ('pending_deploys','phlo_price',78,0),
        ('validators','total_stake',78,0), ('validator_bonds','stake',78,0),
        ('balance_states','bonded_balance_dust',78,0), ('balance_states','unbonded_balance_dust',78,0),
        ('balance_states','bonded_balance_asi',78,77), ('balance_states','unbonded_balance_asi',78,77)
), procedures(signature, args, result, returns_set, volatility) AS (
    VALUES ('public.get_peak_tps(integer,integer)', ARRAY['p_range_hours','p_window_seconds'],
            'public.network_peak_tps_view', true, 's'),
           ('public.refresh_network_tps_seconds(integer,integer)', ARRAY['p_lookback_hours','p_rebuild_minutes'],
            'void', false, 'v')
), incompatible(object) AS (
    SELECT r.kind || ' public.' || r.name ||
        CASE WHEN NOT pg_table_is_visible(c.oid) THEN ' (not visible on search_path)' ELSE '' END FROM relations r
    LEFT JOIN pg_catalog.pg_class c ON c.oid = to_regclass(format('public.%I', r.name))
    WHERE (CASE c.relkind WHEN 'r' THEN 'table' WHEN 'p' THEN 'table' WHEN 'v' THEN 'view' END)
        IS DISTINCT FROM r.kind OR NOT pg_table_is_visible(c.oid)
    UNION ALL
    SELECT format('public.%I.%I (%s)', e.rel, e.col, e.typ) FROM columns e
    LEFT JOIN information_schema.columns c
        ON c.table_schema='public' AND c.table_name=e.rel AND c.column_name=e.col
    WHERE (CASE c.data_type WHEN 'character varying' THEN 'text' ELSE c.data_type END) IS DISTINCT FROM e.typ
    UNION ALL
    SELECT format('public.%I.%I (numeric capacity)', e.rel, e.col) FROM amounts e
    LEFT JOIN information_schema.columns c
        ON c.table_schema='public' AND c.table_name=e.rel AND c.column_name=e.col
    WHERE c.data_type IS DISTINCT FROM 'numeric' OR (c.numeric_precision IS NOT NULL AND
        (c.numeric_precision-c.numeric_scale < e.integer_digits OR c.numeric_scale < e.fractional_digits))
    UNION ALL
    SELECT e.signature FROM procedures e
    LEFT JOIN pg_catalog.pg_proc p ON p.oid = to_regprocedure(e.signature)
    WHERE p.prokind IS DISTINCT FROM 'f' OR p.proargnames IS DISTINCT FROM e.args
        OR p.prorettype IS DISTINCT FROM to_regtype(e.result)
        OR p.proretset IS DISTINCT FROM e.returns_set OR p.provolatile::text IS DISTINCT FROM e.volatility
        OR p.pronargdefaults IS DISTINCT FROM 2
    UNION ALL
    SELECT 'unique key on public.network_tps_seconds(second_start)' WHERE NOT EXISTS (
        SELECT FROM pg_catalog.pg_index i JOIN pg_catalog.pg_attribute a
            ON a.attrelid=i.indrelid AND a.attnum=i.indkey[0]
        WHERE i.indrelid=to_regclass('public.network_tps_seconds') AND a.attname='second_start'
          AND i.indisunique AND i.indisvalid AND i.indimmediate AND i.indpred IS NULL AND i.indnkeyatts=1
    )
)
SELECT object FROM incompatible ORDER BY object
"#;

pub async fn validate(connection: &mut PgConnection) -> Result<()> {
    let incompatible: Vec<String> = sqlx::query_scalar(CHECK)
        .fetch_all(connection)
        .await
        .context("could not inspect the public Indexer schema")?;
    ensure!(
        incompatible.is_empty(),
        concat!(
            "Indexer requires the public schema through migration 009; missing or incompatible: {}. ",
            "Check the database with `python -m src.migrate status` and follow migrations/README.md ",
            "to initialize, adopt or upgrade it before starting the Indexer."
        ),
        incompatible.join(", ")
    );
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sqlx::PgPool;

    pub async fn check_008(pool: &PgPool) -> Result<()> {
        let mut tx = pool.begin().await?;
        // A stale or manually set marker is not evidence that the DDL ran.
        sqlx::query("UPDATE public.indexer_state SET value='009' WHERE key='schema_version'")
            .execute(&mut *tx)
            .await?;
        let error = validate(&mut tx).await.unwrap_err().to_string();
        ensure!(
            error.contains("public.network_tps_seconds")
                && error.contains("get_peak_tps(integer,integer)"),
            "missing migration 009 was not diagnosed: {error}"
        );
        tx.rollback().await?;
        Ok(())
    }

    pub async fn check_009(pool: &PgPool) -> Result<()> {
        let mut tx = pool.begin().await?;
        validate(&mut tx).await.context("clean SQL bootstrap")?;
        sqlx::raw_sql(
            "CREATE TABLE public.alembic_version(version_num varchar(32) PRIMARY KEY);
            INSERT INTO public.alembic_version VALUES ('009');
            ALTER TABLE public.blocks ADD optional_indexer_note text;
            ALTER TABLE public.pending_deploys ALTER COLUMN phlo_price TYPE numeric(79,0);",
        )
        .execute(&mut *tx)
        .await?;
        validate(&mut tx)
            .await
            .context("Alembic-tracked schema with an additive column")?;

        sqlx::raw_sql(
            "CREATE SCHEMA shadow;
            CREATE TABLE shadow.blocks(id bigint);
            SET LOCAL search_path TO shadow, public;",
        )
        .execute(&mut *tx)
        .await?;
        let error = validate(&mut tx).await.unwrap_err().to_string();
        ensure!(
            error.contains("public.blocks (not visible on search_path)"),
            "{error}"
        );
        sqlx::query("SET LOCAL search_path TO public")
            .execute(&mut *tx)
            .await?;

        sqlx::raw_sql(
            "DROP FUNCTION public.get_peak_tps(integer,integer);
            CREATE FUNCTION public.get_peak_tps(integer,integer) RETURNS bigint
            LANGUAGE sql STABLE AS 'SELECT 0::bigint';
            ALTER TABLE public.network_tps_seconds RENAME deployments_count TO old_count;
            ALTER TABLE public.network_tps_seconds DROP CONSTRAINT network_tps_seconds_pkey;
            ALTER TABLE public.pending_deploys ALTER COLUMN phlo_price TYPE numeric(20,0);",
        )
        .execute(&mut *tx)
        .await?;
        let error = validate(&mut tx).await.unwrap_err().to_string();
        for object in [
            "public.get_peak_tps(integer,integer)",
            "public.network_tps_seconds.deployments_count",
            "unique key on public.network_tps_seconds(second_start)",
            "public.pending_deploys.phlo_price",
        ] {
            ensure!(
                error.contains(object),
                "schema error omitted {object}: {error}"
            );
        }
        tx.rollback().await?;
        Ok(())
    }
}
