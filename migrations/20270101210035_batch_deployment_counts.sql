-- Replace the old trigger in place so the migration can coexist with readers.
-- Keep the writer's height-lock order. Counter updates never touch a column
-- of the block_height_upsert trigger. Lock changed owners in hash order.
LOCK TABLE public.deployments IN SHARE ROW EXCLUSIVE MODE;

CREATE OR REPLACE FUNCTION public.update_block_deployment_count() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    change record;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        FOR change IN
            SELECT block_hash, sum(delta) AS delta
            FROM (
                SELECT block_hash, -1 AS delta FROM old_deployments
                UNION ALL
                SELECT block_hash, 1 FROM new_deployments
            ) AS moves
            GROUP BY block_hash
            HAVING sum(delta) <> 0
            ORDER BY block_hash
        LOOP
            UPDATE public.blocks SET deployment_count = deployment_count + change.delta
            WHERE block_hash = change.block_hash;
        END LOOP;
    ELSE
        FOR change IN
            SELECT block_hash, count(*) AS assigned
            FROM changed_deployments
            GROUP BY block_hash
            ORDER BY block_hash
        LOOP
            UPDATE public.blocks SET deployment_count = deployment_count
                + CASE WHEN TG_OP = 'INSERT' THEN change.assigned ELSE -change.assigned END
            WHERE block_hash = change.block_hash;
        END LOOP;
    END IF;
    RETURN NULL;
END;
$$;

-- An upsert fires UPDATE and INSERT separately. Their transition tables
-- contain disjoint sets of affected deployments, either of which can be empty.
CREATE OR REPLACE TRIGGER update_deployment_count
AFTER INSERT ON public.deployments
REFERENCING NEW TABLE AS changed_deployments
FOR EACH STATEMENT EXECUTE FUNCTION public.update_block_deployment_count();

CREATE TRIGGER update_deployment_count_on_delete
AFTER DELETE ON public.deployments
REFERENCING OLD TABLE AS changed_deployments
FOR EACH STATEMENT EXECUTE FUNCTION public.update_block_deployment_count();

CREATE TRIGGER update_deployment_count_on_update
AFTER UPDATE ON public.deployments
REFERENCING OLD TABLE AS old_deployments NEW TABLE AS new_deployments
FOR EACH STATEMENT EXECUTE FUNCTION public.update_block_deployment_count();
