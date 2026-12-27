-- A missing row means this block has no outstanding asynchronous replay.
-- Do not infer completion of older transfers from the presence of blocks.
INSERT INTO public.indexer_state(key,value)
SELECT 'transfer_unverified_from','0'
WHERE EXISTS (SELECT FROM public.blocks WHERE block_number>0)
   OR EXISTS (SELECT FROM public.indexer_state WHERE key='last_indexed_block')
ON CONFLICT (key) DO NOTHING;

CREATE TABLE public.transfer_replay_jobs (
    block_hash varchar(64) PRIMARY KEY REFERENCES public.blocks(block_hash) ON DELETE CASCADE,
    block_number bigint NOT NULL CHECK (block_number > 0),
    deploys jsonb NOT NULL CHECK (jsonb_typeof(deploys) = 'array'),
    queued_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    next_attempt timestamptz NOT NULL DEFAULT clock_timestamp(),
    attempts integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    state text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','exhausted','gone')),
    failure text
);
CREATE INDEX transfer_replay_due ON public.transfer_replay_jobs(next_attempt,block_number,block_hash)
    WHERE state='pending';
CREATE INDEX transfer_replay_height ON public.transfer_replay_jobs(block_number);
