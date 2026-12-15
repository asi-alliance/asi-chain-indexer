-- Safely rebuild existing network_metrics_buckets rows from raw tables.
--
-- Run through psql with ON_ERROR_STOP enabled. The script defaults to a
-- read-only dry run and only updates rows when -v apply=true is supplied.
-- It runs in one transaction under the metrics-cron advisory lock, so an
-- overlapping refresh exits or waits instead of racing the rebuild.
--
-- Optional psql variables:
--   lookback_hours (default 720)  number of hours before the newest bucket
--   bucket_seconds (default 300)  expected existing bucket width
--   apply          (default false) true updates and commits; false rolls back

\if :{?lookback_hours}
\else
\set lookback_hours 720
\endif

\if :{?bucket_seconds}
\else
\set bucket_seconds 300
\endif

\if :{?apply}
\else
\set apply false
\endif

BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '120s';

SELECT pg_advisory_xact_lock(14852, 705);

CREATE TEMP TABLE _nm_rebuild_cfg ON COMMIT DROP AS
SELECT :'lookback_hours'::integer AS lookback_hours,
       :'bucket_seconds'::integer AS bucket_seconds;

DO $$
DECLARE
    cfg record;
    target_count bigint;
BEGIN
    IF to_regclass('public._sqlx_migrations') IS NULL
       OR NOT EXISTS (
           SELECT 1 FROM public._sqlx_migrations
           WHERE version = 20261215010000 AND success
       ) THEN
        RAISE EXCEPTION 'migration 20261215010000_fix_network_metrics_tail must be applied before rebuilding metrics buckets';
    END IF;

    SELECT * INTO cfg FROM _nm_rebuild_cfg;
    IF cfg.lookback_hours IS NULL OR cfg.lookback_hours < 1 OR cfg.lookback_hours > 87600 THEN
        RAISE EXCEPTION 'lookback_hours must be between 1 and 87600';
    END IF;
    IF cfg.bucket_seconds IS NULL OR cfg.bucket_seconds < 60 OR cfg.bucket_seconds > 86400 THEN
        RAISE EXCEPTION 'bucket_seconds must be between 60 and 86400';
    END IF;

    SELECT count(*) INTO target_count FROM public.network_metrics_buckets;
    IF target_count = 0 THEN
        RAISE NOTICE 'network_metrics_buckets is empty; nothing to rebuild';
    END IF;
END $$;

CREATE TEMP TABLE _nm_rebuild_target ON COMMIT DROP AS
WITH bounds AS (
    SELECT max(bucket_start) AS max_start
    FROM public.network_metrics_buckets
)
SELECT b.bucket_start,
       b.bucket_end,
       b.avg_block_time_sec AS old_avg_block_time_sec,
       b.deployments_count AS old_deployments_count,
       b.transfers_count AS old_transfers_count
FROM public.network_metrics_buckets b
CROSS JOIN bounds
CROSS JOIN _nm_rebuild_cfg cfg
WHERE b.bucket_start >= bounds.max_start - make_interval(hours => cfg.lookback_hours)
ORDER BY b.bucket_start;

ALTER TABLE _nm_rebuild_target ADD PRIMARY KEY (bucket_start);

DO $$
DECLARE
    cfg record;
    target_count bigint;
    bad_width bigint;
    expected_count bigint;
    first_start timestamptz;
    last_end timestamptz;
BEGIN
    SELECT * INTO cfg FROM _nm_rebuild_cfg;
    SELECT count(*), min(bucket_start), max(bucket_end)
    INTO target_count, first_start, last_end
    FROM _nm_rebuild_target;

    IF target_count = 0 THEN
        RETURN;
    END IF;

    SELECT count(*) INTO bad_width
    FROM _nm_rebuild_target
    WHERE bucket_end <> bucket_start + make_interval(secs => cfg.bucket_seconds);
    IF bad_width > 0 THEN
        RAISE EXCEPTION '% target bucket(s) do not have the expected %-second width', bad_width, cfg.bucket_seconds;
    END IF;

    expected_count := floor(extract(epoch FROM (last_end - first_start)) / cfg.bucket_seconds)::bigint;
    IF expected_count <> target_count THEN
        RAISE EXCEPTION 'target buckets are not contiguous: found %, expected %', target_count, expected_count;
    END IF;
END $$;

CREATE TEMP TABLE _nm_rebuild_calc ON COMMIT DROP AS
WITH cfg AS (
    SELECT * FROM _nm_rebuild_cfg
),
bounds AS (
    SELECT (extract(epoch FROM (SELECT min(bucket_start) FROM _nm_rebuild_target)) * 1000)::bigint AS start_ms,
           (extract(epoch FROM (SELECT max(bucket_end) FROM _nm_rebuild_target)) * 1000)::bigint AS end_ms,
           (SELECT bucket_seconds::bigint * 1000 FROM cfg) AS bucket_ms
),
block_times AS (
    SELECT b.timestamp,
           (b.timestamp - lag(b.timestamp) OVER (ORDER BY b.timestamp, b.block_hash)) / 1000.0 AS block_time_sec
    FROM public.blocks b
    CROSS JOIN bounds
    WHERE b.timestamp >= bounds.start_ms - 3600000
      AND b.timestamp < bounds.end_ms
),
block_agg AS (
    SELECT floor((bt.timestamp - bounds.start_ms)::numeric / bounds.bucket_ms)::integer AS bucket_index,
           avg(bt.block_time_sec) AS avg_block_time_sec
    FROM block_times bt
    CROSS JOIN bounds
    WHERE bt.timestamp >= bounds.start_ms
    GROUP BY 1
),
deployments_agg AS (
    SELECT floor((d.timestamp - bounds.start_ms)::numeric / bounds.bucket_ms)::integer AS bucket_index,
           count(*)::bigint AS deployments_count
    FROM public.deployments d
    CROSS JOIN bounds
    WHERE d.timestamp >= bounds.start_ms
      AND d.timestamp < bounds.end_ms
    GROUP BY 1
),
transfers_agg AS (
    SELECT floor((t.timestamp - bounds.start_ms)::numeric / bounds.bucket_ms)::integer AS bucket_index,
           count(*)::bigint AS transfers_count
    FROM public.transfers t
    CROSS JOIN bounds
    WHERE t.timestamp >= bounds.start_ms
      AND t.timestamp < bounds.end_ms
    GROUP BY 1
),
buckets AS (
    SELECT t.bucket_start,
           t.bucket_end,
           floor(((extract(epoch FROM t.bucket_start) * 1000)::bigint - bounds.start_ms)::numeric
                 / bounds.bucket_ms)::integer AS bucket_index
    FROM _nm_rebuild_target t
    CROSS JOIN bounds
)
SELECT buckets.bucket_start,
       buckets.bucket_end,
       ba.avg_block_time_sec,
       COALESCE(da.deployments_count, 0)::bigint AS deployments_count,
       COALESCE(ta.transfers_count, 0)::bigint AS transfers_count
FROM buckets
LEFT JOIN block_agg ba USING (bucket_index)
LEFT JOIN deployments_agg da USING (bucket_index)
LEFT JOIN transfers_agg ta USING (bucket_index);

ALTER TABLE _nm_rebuild_calc ADD PRIMARY KEY (bucket_start);

SELECT count(*) AS buckets,
       count(*) FILTER (WHERE t.old_deployments_count IS DISTINCT FROM c.deployments_count) AS deployments_mismatched,
       count(*) FILTER (WHERE t.old_transfers_count IS DISTINCT FROM c.transfers_count) AS transfers_mismatched,
       count(*) FILTER (WHERE t.old_avg_block_time_sec IS DISTINCT FROM c.avg_block_time_sec) AS avg_block_time_mismatched,
       count(*) FILTER (
           WHERE t.old_deployments_count IS DISTINCT FROM c.deployments_count
              OR t.old_transfers_count IS DISTINCT FROM c.transfers_count
              OR t.old_avg_block_time_sec IS DISTINCT FROM c.avg_block_time_sec
       ) AS buckets_mismatched
FROM _nm_rebuild_target t
LEFT JOIN _nm_rebuild_calc c USING (bucket_start);

SELECT t.bucket_start,
       t.old_deployments_count, c.deployments_count AS new_deployments_count,
       t.old_transfers_count, c.transfers_count AS new_transfers_count,
       t.old_avg_block_time_sec, c.avg_block_time_sec AS new_avg_block_time_sec
FROM _nm_rebuild_target t
JOIN _nm_rebuild_calc c USING (bucket_start)
WHERE t.old_deployments_count IS DISTINCT FROM c.deployments_count
   OR t.old_transfers_count IS DISTINCT FROM c.transfers_count
   OR t.old_avg_block_time_sec IS DISTINCT FROM c.avg_block_time_sec
ORDER BY t.bucket_start DESC
LIMIT 10;

\if :apply
WITH updated AS (
    UPDATE public.network_metrics_buckets b
    SET bucket_end = c.bucket_end,
        avg_block_time_sec = c.avg_block_time_sec,
        deployments_count = c.deployments_count,
        transfers_count = c.transfers_count
    FROM _nm_rebuild_calc c
    WHERE b.bucket_start = c.bucket_start
      AND (
          b.bucket_end IS DISTINCT FROM c.bucket_end
          OR b.avg_block_time_sec IS DISTINCT FROM c.avg_block_time_sec
          OR b.deployments_count IS DISTINCT FROM c.deployments_count
          OR b.transfers_count IS DISTINCT FROM c.transfers_count
      )
    RETURNING b.bucket_start
)
SELECT count(*) AS rows_updated FROM updated;

DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM _nm_rebuild_target t
        JOIN public.network_metrics_buckets b USING (bucket_start)
        JOIN _nm_rebuild_calc c USING (bucket_start)
        WHERE b.bucket_end IS DISTINCT FROM c.bucket_end
           OR b.avg_block_time_sec IS DISTINCT FROM c.avg_block_time_sec
           OR b.deployments_count IS DISTINCT FROM c.deployments_count
           OR b.transfers_count IS DISTINCT FROM c.transfers_count
    ) THEN
        RAISE EXCEPTION 'post-rebuild verification failed';
    END IF;
END $$;

COMMIT;
\else
SELECT 'DRY RUN: no rows updated; pass -v apply=true to commit the rebuild' AS note;
ROLLBACK;
\endif
