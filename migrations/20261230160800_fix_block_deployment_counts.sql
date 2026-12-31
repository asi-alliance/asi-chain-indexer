-- Keep the repair and trigger change atomic with respect to the writer.
-- Ordinary SELECTs can continue on their existing snapshots.
LOCK TABLE public.blocks, public.deployments IN SHARE ROW EXCLUSIVE MODE;

CREATE OR REPLACE FUNCTION public.update_block_deployment_count() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND OLD.block_hash IS NOT DISTINCT FROM NEW.block_hash THEN
        RETURN NULL;
    END IF;

    IF TG_OP IN ('DELETE', 'UPDATE') THEN
        UPDATE public.blocks SET deployment_count = deployment_count - 1
        WHERE block_hash = OLD.block_hash;
    END IF;
    IF TG_OP IN ('INSERT', 'UPDATE') THEN
        UPDATE public.blocks SET deployment_count = deployment_count + 1
        WHERE block_hash = NEW.block_hash;
    END IF;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE TRIGGER update_deployment_count
AFTER INSERT OR DELETE OR UPDATE OF block_hash ON public.deployments
FOR EACH ROW EXECUTE FUNCTION public.update_block_deployment_count();

-- A former owner can have no deployments left. Include those blocks and
-- repair NULL counters as well, without rewriting rows that already agree.
WITH drift AS (
    SELECT b.block_hash, count(d.block_hash)::integer AS assigned
    FROM public.blocks b
    LEFT JOIN public.deployments d ON d.block_hash = b.block_hash
    GROUP BY b.block_hash, b.deployment_count
    HAVING b.deployment_count IS DISTINCT FROM count(d.block_hash)
)
UPDATE public.blocks b
SET deployment_count = drift.assigned
FROM drift
WHERE b.block_hash = drift.block_hash;
