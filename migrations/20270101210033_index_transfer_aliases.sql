-- The writer appends immutable calls. A replay of an existing observation
-- takes the conflict UPDATE path, so it never appears in inserted_calls.
LOCK TABLE public.native_transfer_calls IN SHARE ROW EXCLUSIVE MODE;

CREATE TABLE public.native_transfer_repeated_deploys (
    deploy_id varchar(160) PRIMARY KEY
);

INSERT INTO public.native_transfer_repeated_deploys (deploy_id)
SELECT deploy_id FROM public.native_transfer_calls
WHERE event_index = 0 GROUP BY deploy_id HAVING count(*) > 1;

CREATE FUNCTION public.track_repeated_transfer_deploys() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    -- Serialize siblings in the same order as the replay writer. At READ
    -- COMMITTED the next statement sees calls committed during the wait.
    PERFORM d.deploy_id FROM public.deployments d
    JOIN (SELECT DISTINCT deploy_id FROM inserted_calls WHERE event_index = 0) n
      ON n.deploy_id = d.deploy_id
    ORDER BY d.deploy_id FOR NO KEY UPDATE OF d;

    INSERT INTO public.native_transfer_repeated_deploys (deploy_id)
    SELECT DISTINCT n.deploy_id FROM inserted_calls n
    WHERE n.event_index = 0 AND EXISTS (
        SELECT FROM public.native_transfer_calls c
        WHERE c.deploy_id = n.deploy_id AND c.event_index = 0 AND c.id <> n.id
    )
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;

CREATE TRIGGER track_repeated_transfer_deploys
AFTER INSERT ON public.native_transfer_calls
REFERENCING NEW TABLE AS inserted_calls
FOR EACH STATEMENT EXECUTE FUNCTION public.track_repeated_transfer_deploys();

-- Exact ancestry answers for unresolved endpoints at previously seen merges.
-- These are disposable hints. A cache miss always falls back to parent edges.
CREATE TABLE public.native_transfer_alias_reach (
    merge_hash varchar(64) NOT NULL,
    target_hash varchar(64) NOT NULL,
    reached boolean NOT NULL,
    PRIMARY KEY (merge_hash, target_hash)
);
