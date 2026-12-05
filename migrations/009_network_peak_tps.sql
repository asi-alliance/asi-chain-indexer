-- Peak deployment throughput from a per-second rollup.
-- The rollup keeps the raw deployment timestamps out of dashboard queries and
-- lets the explorer ask for an exact 1-second peak over any retained range.
BEGIN;

-- Schema holder for Hasura, which needs a tracked table type for the
-- get_peak_tps() return value. The view itself always returns 0 rows.
CREATE OR REPLACE VIEW public.network_peak_tps_view AS
SELECT 0::numeric   AS peak_tps,
       now()        AS window_start,
       now()        AS window_end,
       0::bigint    AS deployments_count,
       1::integer    AS window_seconds,
       24::integer   AS range_hours
LIMIT 0;

COMMENT ON VIEW public.network_peak_tps_view IS
    'Schema holder for peak TPS results. Used by Hasura as the return type of get_peak_tps.';

-- Per-second counts of included deployments. Sparse: only seconds with at
-- least one deployment are stored. Kept in sync by refresh_network_tps_seconds().
CREATE TABLE IF NOT EXISTS public.network_tps_seconds
(
    second_start      timestamptz PRIMARY KEY,
    deployments_count bigint      NOT NULL CHECK (deployments_count > 0)
);

-- Descending count first lets a 1-second peak within a range stop as soon as
-- the index scan reaches the highest count inside the range.
CREATE INDEX IF NOT EXISTS idx_network_tps_seconds_peak
    ON public.network_tps_seconds (deployments_count DESC, second_start);

COMMENT ON TABLE public.network_tps_seconds IS
    'Per-second counts of included deployments, used by get_peak_tps().';

-- Incremental refresh for the per-second rollup. The metrics-cron calls this
-- after refresh_network_metrics_buckets(). On the first call it backfills
-- p_lookback_hours; later calls recompute a short tail so late-indexed
-- deployments and reorg removals are reflected.
CREATE OR REPLACE FUNCTION public.refresh_network_tps_seconds(
    p_lookback_hours integer DEFAULT 720,
    p_rebuild_minutes integer DEFAULT 10
)
    RETURNS void
    LANGUAGE plpgsql
AS
$$
DECLARE
    v_max_ts         timestamptz;
    v_range_end      timestamptz;
    v_backfill_start timestamptz;
    v_backfill_ms    bigint;
    v_range_end_ms   bigint;
    v_has_rows       boolean;
BEGIN
    IF p_lookback_hours < 0 OR p_lookback_hours > 87600 THEN
        RAISE EXCEPTION 'p_lookback_hours must be between 0 and 87600';
    END IF;
    IF p_rebuild_minutes < 1 OR p_rebuild_minutes > 1440 THEN
        RAISE EXCEPTION 'p_rebuild_minutes must be between 1 and 1440';
    END IF;

    -- Use the same data edge as refresh_network_metrics_buckets(). Blocks are
    -- included because the rollup may need to advance through quiet periods.
    SELECT GREATEST(
                   COALESCE((SELECT max(to_timestamp(timestamp / 1000.0)) FROM blocks),
                            '-infinity'::timestamptz),
                   COALESCE((SELECT max(to_timestamp(timestamp / 1000.0)) FROM deployments),
                            '-infinity'::timestamptz),
                   COALESCE((SELECT max(to_timestamp(timestamp / 1000.0)) FROM transfers),
                            '-infinity'::timestamptz)
           )
    INTO v_max_ts;

    IF v_max_ts IS NULL OR v_max_ts = '-infinity'::timestamptz THEN
        RETURN;
    END IF;

    v_range_end := v_max_ts + interval '1 second';

    SELECT EXISTS (SELECT 1 FROM public.network_tps_seconds) INTO v_has_rows;

    IF NOT v_has_rows THEN
        v_backfill_start := CASE
            WHEN p_lookback_hours = 0 THEN '-infinity'::timestamptz
            ELSE v_range_end - (p_lookback_hours || ' hours')::interval
        END;
    ELSE
        -- Recompute the newest few minutes unconditionally. This catches
        -- deployments indexed after their second was first aggregated and
        -- removes counts for deployments deleted by a reorg.
        SELECT GREATEST(
                       CASE
                           WHEN p_lookback_hours = 0 THEN '-infinity'::timestamptz
                           ELSE v_range_end - (p_lookback_hours || ' hours')::interval
                       END,
                       COALESCE(max(second_start), v_range_end)
                           - (p_rebuild_minutes || ' minutes')::interval
               )
        INTO v_backfill_start
        FROM public.network_tps_seconds;
    END IF;

    IF v_backfill_start >= v_range_end THEN
        RETURN;
    END IF;

    -- -infinity cannot be converted to a bigint epoch, so use the bigint
    -- minimum for an all-history backfill.
    IF v_backfill_start = '-infinity'::timestamptz THEN
        v_backfill_ms := -9223372036854775808;
    ELSE
        v_backfill_ms := (EXTRACT(EPOCH FROM v_backfill_start) * 1000)::bigint;
    END IF;
    v_range_end_ms := (EXTRACT(EPOCH FROM v_range_end) * 1000)::bigint;

    DELETE FROM public.network_tps_seconds
    WHERE second_start >= v_backfill_start
      AND second_start < v_range_end;

    INSERT INTO public.network_tps_seconds (second_start, deployments_count)
    SELECT date_trunc('second', to_timestamp(d.timestamp / 1000.0)),
           count(*)::bigint
    FROM public.deployments d
    WHERE d.timestamp >= v_backfill_ms
      AND d.timestamp < v_range_end_ms
    GROUP BY 1
    ON CONFLICT (second_start) DO UPDATE
        SET deployments_count = EXCLUDED.deployments_count;
END;
$$;

COMMENT ON FUNCTION public.refresh_network_tps_seconds IS
    'Incrementally fills network_tps_seconds for the last N hours with a short rebuild overlap.';

-- Peak throughput over a sliding window. p_range_hours = 0 means all retained
-- history. p_window_seconds = 1 is index-optimized; wider windows aggregate the
-- per-second rollup at second resolution.
CREATE OR REPLACE FUNCTION public.get_peak_tps(
    p_range_hours integer DEFAULT 24,
    p_window_seconds integer DEFAULT 1
)
    RETURNS SETOF public.network_peak_tps_view
    LANGUAGE plpgsql
    STABLE
AS
$$
DECLARE
    v_range_end   timestamptz;
    v_range_start timestamptz;
BEGIN
    IF p_range_hours < 0 OR p_range_hours > 87600 THEN
        RAISE EXCEPTION 'p_range_hours must be between 0 and 87600';
    END IF;
    IF p_window_seconds < 1 OR p_window_seconds > 3600 THEN
        RAISE EXCEPTION 'p_window_seconds must be between 1 and 3600';
    END IF;

    SELECT max(second_start) + interval '1 second'
    INTO v_range_end
    FROM public.network_tps_seconds;

    IF v_range_end IS NULL THEN
        RETURN QUERY
            SELECT 0::numeric, NULL::timestamptz, NULL::timestamptz,
                   0::bigint, p_window_seconds, p_range_hours;
        RETURN;
    END IF;

    v_range_start := CASE
        WHEN p_range_hours = 0 THEN NULL
        ELSE v_range_end - (p_range_hours || ' hours')::interval
    END;

    IF p_window_seconds = 1 THEN
        RETURN QUERY
            SELECT s.deployments_count::numeric,
                   s.second_start,
                   s.second_start + interval '1 second',
                   s.deployments_count,
                   1,
                   p_range_hours
            FROM public.network_tps_seconds s
            WHERE (v_range_start IS NULL OR s.second_start >= v_range_start)
              AND s.second_start < v_range_end
            ORDER BY s.deployments_count DESC, s.second_start
            LIMIT 1;
    ELSE
        -- The frame is dynamic, so build only the integer frame width into
        -- the statement. p_window_seconds is validated above.
        RETURN QUERY EXECUTE format($query$
            WITH windows AS (SELECT s.second_start,
                                    SUM(s.deployments_count) OVER (
                                        ORDER BY s.second_start
                                        RANGE BETWEEN CURRENT ROW
                                            AND interval '%s seconds' FOLLOWING
                                        )::bigint AS deployments_count
                             FROM public.network_tps_seconds s
                             WHERE ($1 IS NULL OR s.second_start >= $1)
                               AND s.second_start < $2)
            SELECT w.deployments_count::numeric / %s,
                   w.second_start,
                   w.second_start + interval '%s seconds',
                   w.deployments_count,
                   %s,
                   $3
            FROM windows w
            ORDER BY w.deployments_count DESC, w.second_start
            LIMIT 1
        $query$,
            p_window_seconds - 1,
            p_window_seconds,
            p_window_seconds,
            p_window_seconds)
            USING v_range_start, v_range_end, p_range_hours;
    END IF;

    IF NOT FOUND THEN
        RETURN QUERY
            SELECT 0::numeric, NULL::timestamptz, NULL::timestamptz,
                   0::bigint, p_window_seconds, p_range_hours;
    END IF;
END;
$$;

COMMENT ON FUNCTION public.get_peak_tps IS
    'Highest deployment throughput over a sliding window in the selected range, from network_tps_seconds.';

COMMIT;
