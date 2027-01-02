use anyhow::{Context, Result, ensure};
use sqlx::PgConnection;
use std::collections::BTreeMap;

// Structural catalog used by `migrate baseline`. It compares SQL definitions,
// not data, and ignores the migration bookkeeping tables.
const CATALOG: &str = r#"
WITH relations AS (
    SELECT c.oid, c.relname, c.relkind, c.relowner FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = 'public' AND c.relkind IN ('r', 'v')
      AND c.relname NOT IN ('alembic_version', '_sqlx_migrations')
), objects AS (
    SELECT 'relation:' || relname AS key, relkind::text AS definition FROM relations
    UNION ALL
    SELECT 'column:' || r.relname || ':' || a.attname,
           json_build_array(format_type(a.atttypid, a.atttypmod), a.attnotnull,
                            a.attgenerated, pg_get_expr(d.adbin, d.adrelid))::text
    FROM relations r JOIN pg_attribute a ON a.attrelid = r.oid
    LEFT JOIN pg_attrdef d ON d.adrelid = r.oid AND d.adnum = a.attnum
    WHERE a.attnum > 0 AND NOT a.attisdropped
    UNION ALL
    SELECT 'constraint:' || r.relname || ':' || c.conname, pg_get_constraintdef(c.oid)
    FROM relations r JOIN pg_constraint c ON c.conrelid = r.oid
    UNION ALL
    SELECT 'index:' || i.relname,
           json_build_array(pg_get_indexdef(i.oid), x.indisvalid, x.indisready)::text
    FROM relations r JOIN pg_index x ON x.indrelid = r.oid
    JOIN pg_class i ON i.oid = x.indexrelid
    UNION ALL
    SELECT 'view:' || relname, pg_get_viewdef(oid) FROM relations WHERE relkind = 'v'
    UNION ALL
    SELECT 'trigger:' || r.relname || ':' || t.tgname,
           json_build_array(pg_get_triggerdef(t.oid), t.tgenabled)::text
    FROM relations r JOIN pg_trigger t ON t.tgrelid = r.oid WHERE NOT t.tgisinternal
    UNION ALL
    -- Internal trigger names contain database-local OIDs; use their FK and role.
    SELECT 'fk-trigger:' || r.relname || ':' || c.conname || ':' ||
           n.nspname || '.' || target.relname || ':' || p.proname,
           json_build_array(pn.nspname, t.tgtype, t.tgenabled,
                            t.tgdeferrable, t.tginitdeferred)::text
    FROM relations r JOIN pg_constraint c ON c.conrelid = r.oid AND c.contype = 'f'
    JOIN pg_trigger t ON t.tgconstraint = c.oid AND t.tgisinternal
    JOIN pg_class target ON target.oid = t.tgrelid
    JOIN pg_namespace n ON n.oid = target.relnamespace
    JOIN pg_proc p ON p.oid = t.tgfoid
    JOIN pg_namespace pn ON pn.oid = p.pronamespace
    UNION ALL
    -- Sequence allocation state is data; only structure and ownership are compared.
    SELECT 'sequence:' || r.relname || ':' || a.attname || ':' ||
           n.nspname || '.' || s.relname,
           json_build_array(format_type(q.seqtypid, NULL), q.seqstart,
                            q.seqincrement, q.seqmin, q.seqmax, q.seqcache,
                            q.seqcycle, d.deptype, s.relowner = r.relowner)::text
    FROM relations r JOIN pg_attribute a ON a.attrelid = r.oid
    JOIN pg_depend d ON d.refclassid = 'pg_class'::regclass AND d.refobjid = r.oid
                    AND d.refobjsubid = a.attnum AND d.classid = 'pg_class'::regclass
                    AND d.deptype IN ('a', 'i')
    JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S'
    JOIN pg_namespace n ON n.oid = s.relnamespace
    JOIN pg_sequence q ON q.seqrelid = s.oid
    WHERE a.attnum > 0 AND NOT a.attisdropped
    UNION ALL
    SELECT 'function:' || p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')',
           pg_get_functiondef(p.oid)
    FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
    WHERE n.nspname = 'public' AND p.prokind = 'f'
      AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass
                      AND d.objid = p.oid AND d.deptype = 'e')
)
SELECT key, definition FROM objects ORDER BY key
"#;

/// Full structural catalog of the public schema, excluding migration bookkeeping.
pub async fn catalog(connection: &mut PgConnection) -> Result<BTreeMap<String, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as(CATALOG)
        .fetch_all(&mut *connection)
        .await
        .context("could not inspect the public Indexer schema")?;
    Ok(rows.into_iter().collect())
}

// Check the writer's dependencies and the public peak-TPS contract in one
// catalog snapshot. The baseline and adopted legacy schemas both produce these
// objects.
// Neither version markers nor unrelated additions determine compatibility.
const CHECK: &str = r#"
WITH relations(name, kind) AS (
    SELECT unnest(ARRAY['blocks','block_parents','block_validators','deployments','transfers',
        'pending_deploys','validators','validator_bonds','balance_states','epoch_transitions',
        'network_stats','indexer_state','native_transfer_calls','native_transfer_results',
        'native_transfer_repeated_deploys','native_transfer_alias_reach',
        'native_transfer_result_aliases','block_heights','network_tps_seconds','transfer_replay_jobs']), 'table'
    UNION ALL SELECT unnest(ARRAY['native_transfer_lifecycle','block_heights_view','network_peak_tps_view']), 'view'
), columns(rel, col, typ) AS (
    VALUES ('blocks','token_decimals','integer'), ('blocks','block_size','bigint'),
        ('blocks','deployment_count','integer'),
        ('native_transfer_repeated_deploys','deploy_id','text'),
        ('native_transfer_alias_reach','target_hash','text'),
        ('native_transfer_alias_reach','merge_hash','text'),
        ('native_transfer_alias_reach','reached','boolean'),
        ('transfer_replay_jobs','block_hash','text'), ('transfer_replay_jobs','block_number','bigint'),
        ('transfer_replay_jobs','deploys','jsonb'), ('transfer_replay_jobs','state','text'),
        ('transfer_replay_jobs','attempts','integer'), ('transfer_replay_jobs','failure','text'),
        ('transfer_replay_jobs','unresolved_parents','integer'),
        ('transfer_replay_jobs','queued_at','timestamp with time zone'),
        ('transfer_replay_jobs','next_attempt','timestamp with time zone'),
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
    -- AFTER STATEMENT triggers have only the INSERT (4), DELETE (8) or UPDATE (16) bit.
    SELECT 'trigger public.deployments.' || e.name
    FROM (VALUES
        ('update_deployment_count', 4, NULL, 'changed_deployments'),
        ('update_deployment_count_on_delete', 8, 'changed_deployments', NULL),
        ('update_deployment_count_on_update', 16, 'old_deployments', 'new_deployments')
    ) AS e(name, event, old_table, new_table)
    WHERE NOT EXISTS (
        SELECT FROM pg_catalog.pg_trigger t
        WHERE t.tgrelid=to_regclass('public.deployments') AND t.tgname=e.name
          AND t.tgfoid=to_regprocedure('public.update_block_deployment_count()')
          AND t.tgenabled IN ('O','A') AND t.tgtype=e.event
          AND t.tgoldtable::text IS NOT DISTINCT FROM e.old_table
          AND t.tgnewtable::text IS NOT DISTINCT FROM e.new_table
    )
    UNION ALL
    SELECT 'trigger public.native_transfer_calls.track_repeated_transfer_deploys' WHERE NOT EXISTS (
        SELECT FROM pg_catalog.pg_trigger t
        WHERE t.tgrelid=to_regclass('public.native_transfer_calls')
          AND t.tgname='track_repeated_transfer_deploys'
          AND t.tgfoid=to_regprocedure('public.track_repeated_transfer_deploys()')
          AND t.tgenabled IN ('O','A') AND t.tgtype=4 -- AFTER INSERT, statement level
          AND t.tgnewtable='inserted_calls'
    )
    UNION ALL
    SELECT 'trigger public.transfer_replay_jobs.' || e.name
    FROM (VALUES
        ('count_replay_parents', 7), -- BEFORE INSERT ROW
        ('update_replay_children', 13) -- AFTER INSERT OR DELETE ROW
    ) AS e(name, kind)
    WHERE NOT EXISTS (
        SELECT FROM pg_catalog.pg_trigger t
        WHERE t.tgrelid=to_regclass('public.transfer_replay_jobs')
          AND t.tgname=e.name AND t.tgtype=e.kind AND t.tgenabled IN ('O','A')
          AND t.tgfoid=to_regprocedure(format('public.%I()', e.name))
          AND t.tgqual IS NULL
    )
    UNION ALL
    SELECT 'index public.transfer_replay_ready' WHERE NOT EXISTS (
        SELECT FROM pg_catalog.pg_index i
        WHERE i.indrelid=to_regclass('public.transfer_replay_jobs')
          AND i.indexrelid=to_regclass('public.transfer_replay_ready')
          AND i.indisvalid AND i.indisready AND i.indpred IS NOT NULL
    )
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
            "Indexer requires the ASI Chain Indexer schema baseline; missing or incompatible: {}. ",
            "Check the database with `asi-chain-indexer migrate status` and follow migrations/README.md ",
            "to initialize, baseline or upgrade it before starting the Indexer."
        ),
        incompatible.join(", ")
    );
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sqlx::PgPool;

    pub async fn check_baseline(pool: &PgPool) -> Result<()> {
        let mut tx = pool.begin().await?;
        validate(&mut tx).await.context("clean schema baseline")?;
        sqlx::raw_sql(
            // Databases adopted at revision 009 retain the Alembic tracking table.
            "CREATE TABLE public.alembic_version(version_num varchar(32) PRIMARY KEY);
            INSERT INTO public.alembic_version VALUES ('009');
            ALTER TABLE public.blocks ADD optional_indexer_note text;
            ALTER TABLE public.pending_deploys ALTER COLUMN phlo_price TYPE numeric(79,0);",
        )
        .execute(&mut *tx)
        .await?;
        validate(&mut tx)
            .await
            .context("legacy adopted schema with an additive column")?;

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
            ALTER TABLE public.deployments DISABLE TRIGGER update_deployment_count;
            ALTER TABLE public.native_transfer_calls DISABLE TRIGGER track_repeated_transfer_deploys;
            DROP TRIGGER update_deployment_count_on_delete ON public.deployments;
            CREATE OR REPLACE TRIGGER update_deployment_count_on_update
            AFTER UPDATE ON public.deployments
            REFERENCING OLD TABLE AS wrong_name NEW TABLE AS new_deployments
            FOR EACH STATEMENT EXECUTE FUNCTION public.update_block_deployment_count();
            ALTER TABLE public.transfer_replay_jobs DISABLE TRIGGER count_replay_parents;
            DROP TRIGGER update_replay_children ON public.transfer_replay_jobs;
            DROP INDEX public.transfer_replay_ready;
            ALTER TABLE public.pending_deploys ALTER COLUMN phlo_price TYPE numeric(20,0);",
        )
        .execute(&mut *tx)
        .await?;
        let error = validate(&mut tx).await.unwrap_err().to_string();
        for object in [
            "public.get_peak_tps(integer,integer)",
            "public.network_tps_seconds.deployments_count",
            "unique key on public.network_tps_seconds(second_start)",
            "public.deployments.update_deployment_count",
            "public.native_transfer_calls.track_repeated_transfer_deploys",
            "public.deployments.update_deployment_count_on_delete",
            "public.deployments.update_deployment_count_on_update",
            "public.transfer_replay_jobs.count_replay_parents",
            "public.transfer_replay_jobs.update_replay_children",
            "index public.transfer_replay_ready",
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
