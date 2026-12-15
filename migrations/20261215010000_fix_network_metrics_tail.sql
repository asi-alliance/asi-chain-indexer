-- Recompute the newest network metrics bucket on every refresh.
--
-- The previous revision advanced v_range_start to max(bucket_end) on every
-- run. When max(timestamp) first entered a new bucket, it inserted that bucket
-- while only a prefix of its rows existed, then skipped over the bucket on the
-- next run. Rows indexed later into that bucket were never counted.
--
-- Resume at the newest existing bucket_start instead so the current trailing
-- bucket is upserted on every run until it is complete. Once max(timestamp)
-- crosses its end, the same query recomputes the completed bucket and creates
-- the next trailing bucket. The bucket-generation bound also omits the empty
-- bucket that previously started at v_range_end when the span was an exact
-- multiple of the bucket width.

CREATE OR REPLACE FUNCTION public.refresh_network_metrics_buckets(
    p_lookback_hours integer DEFAULT 720,
    p_bucket_seconds integer DEFAULT 600
) RETURNS void
    LANGUAGE plpgsql
    AS $$
DECLARE
    v_max_ms       bigint;
    v_range_end    timestamptz;
    v_range_start  timestamptz;
    v_latest_start timestamptz;
    v_start_ms     bigint;
    v_end_ms       bigint;
    v_bucket_ms    bigint;
BEGIN
    IF p_lookback_hours IS NULL OR p_lookback_hours < 0 OR p_lookback_hours > 87600 THEN
        RAISE EXCEPTION 'p_lookback_hours must be between 0 and 87600';
    END IF;
    IF p_bucket_seconds IS NULL OR p_bucket_seconds < 60 OR p_bucket_seconds > 86400 THEN
        RAISE EXCEPTION 'p_bucket_seconds must be between 60 and 86400';
    END IF;

    IF NOT pg_try_advisory_xact_lock(14852, 705) THEN
        RETURN;
    END IF;

    -- max(timestamp) uses the timestamp indexes; max(to_timestamp(...)) did not.
    SELECT GREATEST(
                   COALESCE((SELECT max(timestamp) FROM public.blocks), 0),
                   COALESCE((SELECT max(timestamp) FROM public.deployments), 0),
                   COALESCE((SELECT max(timestamp) FROM public.transfers), 0)
           )
    INTO v_max_ms;

    IF v_max_ms IS NULL OR v_max_ms <= 0 THEN
        RETURN;
    END IF;

    v_range_end := to_timestamp(v_max_ms / 1000.0) + interval '1 second';
    v_range_start := v_range_end - make_interval(hours => p_lookback_hours);

    -- Recompute the newest existing bucket inside the window. Do not advance
    -- to max(bucket_end): that skipped the bucket that was still receiving
    -- rows. With an empty table this starts the lookback backfill.
    SELECT max(bucket_start)
    INTO v_latest_start
    FROM public.network_metrics_buckets
    WHERE bucket_end > v_range_start
      AND bucket_start < v_range_end;

    IF v_latest_start IS NOT NULL THEN
        v_range_start := GREATEST(v_range_start, v_latest_start);
    END IF;

    IF v_range_start >= v_range_end THEN
        RETURN;
    END IF;

    v_start_ms := (extract(epoch FROM v_range_start) * 1000)::bigint;
    v_end_ms := (extract(epoch FROM v_range_end) * 1000)::bigint;
    v_bucket_ms := p_bucket_seconds::bigint * 1000;

    WITH bucket_ranges AS (
        SELECT gs AS bucket_index,
               v_range_start + (gs * p_bucket_seconds) * interval '1 second' AS bucket_start,
               v_range_start + ((gs + 1) * p_bucket_seconds) * interval '1 second' AS bucket_end
        FROM generate_series(
                     0,
                     GREATEST(0, floor((v_end_ms - 1 - v_start_ms)::numeric / v_bucket_ms)::int)
             ) AS gs
    ),
    -- One hour of pre-roll gives the first in-range block a predecessor for
    -- its block time without scanning the full block history.
    block_times AS (
        SELECT b.timestamp,
               (b.timestamp - lag(b.timestamp) OVER (ORDER BY b.timestamp, b.block_hash)) / 1000.0 AS block_time_sec
        FROM public.blocks b
        WHERE b.timestamp >= v_start_ms - 3600000
          AND b.timestamp < v_end_ms
    ),
    block_agg AS (
        SELECT floor((bt.timestamp - v_start_ms)::numeric / v_bucket_ms)::int AS bucket_index,
               avg(bt.block_time_sec) AS avg_block_time_sec
        FROM block_times bt
        WHERE bt.timestamp >= v_start_ms
        GROUP BY 1
    ),
    deployments_agg AS (
        SELECT floor((d.timestamp - v_start_ms)::numeric / v_bucket_ms)::int AS bucket_index,
               count(*) AS deployments_count
        FROM public.deployments d
        WHERE d.timestamp >= v_start_ms
          AND d.timestamp < v_end_ms
        GROUP BY 1
    ),
    transfers_agg AS (
        SELECT floor((t.timestamp - v_start_ms)::numeric / v_bucket_ms)::int AS bucket_index,
               count(*) AS transfers_count
        FROM public.transfers t
        WHERE t.timestamp >= v_start_ms
          AND t.timestamp < v_end_ms
        GROUP BY 1
    )
    INSERT INTO public.network_metrics_buckets AS b
        (bucket_start, bucket_end, avg_block_time_sec, deployments_count, transfers_count)
    SELECT br.bucket_start,
           br.bucket_end,
           ba.avg_block_time_sec,
           COALESCE(da.deployments_count, 0),
           COALESCE(ta.transfers_count, 0)
    FROM bucket_ranges br
             LEFT JOIN block_agg ba USING (bucket_index)
             LEFT JOIN deployments_agg da USING (bucket_index)
             LEFT JOIN transfers_agg ta USING (bucket_index)
    ON CONFLICT (bucket_start) DO UPDATE
        SET bucket_end         = EXCLUDED.bucket_end,
            avg_block_time_sec = EXCLUDED.avg_block_time_sec,
            deployments_count  = EXCLUDED.deployments_count,
            transfers_count    = EXCLUDED.transfers_count;
END;
$$;

COMMENT ON FUNCTION public.refresh_network_metrics_buckets(integer, integer)
    IS 'Single-pass incremental rollup that re-upserts the trailing bucket; advisory-locked and index-friendly.';
