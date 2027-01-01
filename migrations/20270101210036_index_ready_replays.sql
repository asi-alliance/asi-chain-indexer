-- The writer inserts immutable parent edges before inserting a job. A stopped
-- or delayed parent remains a dependency until its ledger transaction commits.
ALTER TABLE public.transfer_replay_jobs
    ADD COLUMN unresolved_parents integer NOT NULL DEFAULT 0 CHECK (unresolved_parents >= 0);

UPDATE public.transfer_replay_jobs j
SET unresolved_parents = dependencies.n
FROM (
    SELECT p.block_hash, count(*) AS n
    FROM public.transfer_replay_jobs child
    JOIN public.block_parents p ON p.block_hash = child.block_hash
    JOIN public.transfer_replay_jobs parent ON parent.block_hash = p.parent_hash
    GROUP BY p.block_hash
) dependencies
WHERE j.block_hash = dependencies.block_hash;

DROP INDEX public.transfer_replay_due;
CREATE INDEX transfer_replay_ready ON public.transfer_replay_jobs(next_attempt,block_number,block_hash)
    WHERE state='pending' AND unresolved_parents=0;
CREATE INDEX transfer_replay_sample ON public.transfer_replay_jobs
    ((state IN ('exhausted','gone')) DESC,block_number,block_hash);

-- Count and lock in the same read. A concurrent FOR UPDATE by publish_replay
-- either waits for this child to commit or wins first. In the latter case
-- READ COMMITTED skips the deleted parent when the locking read resumes.
CREATE FUNCTION public.count_replay_parents() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    SELECT count(*) INTO NEW.unresolved_parents
    FROM (
        SELECT parent.block_hash
        FROM public.block_parents p
        JOIN public.transfer_replay_jobs parent ON parent.block_hash = p.parent_hash
        WHERE p.block_hash = NEW.block_hash
        ORDER BY parent.block_hash FOR KEY SHARE OF parent
    ) parents;
    RETURN NEW;
END;
$$;

CREATE TRIGGER count_replay_parents BEFORE INSERT ON public.transfer_replay_jobs
FOR EACH ROW EXECUTE FUNCTION public.count_replay_parents();

-- Distinct parents can finish concurrently and share several children. Lock
-- those children in a stable order and decrement the current tuple each time.
CREATE FUNCTION public.update_replay_children() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    parent_hash_to_check text := CASE WHEN TG_OP = 'DELETE' THEN OLD.block_hash ELSE NEW.block_hash END;
    child_hash text;
BEGIN
    FOR child_hash IN
        SELECT child.block_hash
        FROM public.block_parents p
        JOIN public.transfer_replay_jobs child ON child.block_hash = p.block_hash
        WHERE p.parent_hash = parent_hash_to_check
        ORDER BY child.block_hash FOR NO KEY UPDATE OF child
    LOOP
        IF TG_OP = 'DELETE' THEN
            UPDATE public.transfer_replay_jobs SET unresolved_parents = unresolved_parents - 1
            WHERE block_hash = child_hash;
        ELSE
            -- A previously missing parent arrived late, or both jobs were
            -- inserted in one statement. Recount to avoid counting it twice.
            UPDATE public.transfer_replay_jobs SET unresolved_parents = (
                SELECT count(*) FROM public.block_parents p
                JOIN public.transfer_replay_jobs parent ON parent.block_hash = p.parent_hash
                WHERE p.block_hash = child_hash
            ) WHERE block_hash = child_hash;
        END IF;
    END LOOP;
    RETURN NULL;
END;
$$;

CREATE TRIGGER update_replay_children AFTER INSERT OR DELETE ON public.transfer_replay_jobs
FOR EACH ROW EXECUTE FUNCTION public.update_replay_children();
