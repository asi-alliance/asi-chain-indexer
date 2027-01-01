-- Hasura calls these functions in read-only transactions. Keep the FIFO and
-- visited set local to the statement, without temporary tables or writes.
CREATE FUNCTION public.walk_block_dag(p_start varchar, p_descendants boolean)
RETURNS TABLE (visited_hash varchar, distance integer)
LANGUAGE plpgsql STABLE STRICT AS $$
DECLARE
    max_blocks CONSTANT integer := 100000;
    max_edges CONSTANT integer := 500000;
    max_comparisons CONSTANT integer := 2000000;
    -- Bucket heads and collision links are queue positions. Always compare
    -- the complete hash, including when two hashes share a bucket.
    heads integer[] := array_fill(0, ARRAY[65536], ARRAY[0]);
    links integer[] := ARRAY[0];
    hashes varchar[] := ARRAY[p_start];
    depths integer[] := ARRAY[0];
    first integer := 1;
    last integer := 1;
    edges integer := 0;
    comparisons integer := 0;
    current_hash varchar;
    neighbor varchar;
    bucket integer;
    pos integer;
BEGIN
    -- Neither block_parents column can match a longer input.
    IF length(p_start) > 64 THEN
        RETURN;
    END IF;
    heads[hashtext(p_start) & 65535] := first;
    WHILE first <= last LOOP
        current_hash := hashes[first];
        -- Only one branch runs. Each direction has an index on its lookup key.
        FOR neighbor IN
            SELECT bp.parent_hash FROM public.block_parents bp
            WHERE NOT p_descendants AND bp.block_hash = current_hash
            UNION ALL
            SELECT bp.block_hash FROM public.block_parents bp
            WHERE p_descendants AND bp.parent_hash = current_hash
        LOOP
            edges := edges + 1;
            IF edges > max_edges THEN
                RAISE EXCEPTION 'Block traversal exceeded % edges', max_edges USING ERRCODE = '54000';
            END IF;
            bucket := hashtext(neighbor) & 65535;
            pos := heads[bucket];
            WHILE pos <> 0 LOOP
                comparisons := comparisons + 1;
                IF comparisons > max_comparisons THEN
                    RAISE EXCEPTION 'Block traversal exceeded its comparison budget' USING ERRCODE = '54000';
                END IF;
                EXIT WHEN hashes[pos] = neighbor;
                pos := links[pos];
            END LOOP;
            CONTINUE WHEN pos <> 0;

            -- The first discovery in breadth-first order is the shortest path.
            -- Position one is the input, excluded from the result and budget.
            IF last - 1 >= max_blocks THEN
                RAISE EXCEPTION 'Block traversal exceeded % blocks', max_blocks USING ERRCODE = '54000';
            END IF;
            last := last + 1;
            hashes[last] := neighbor;
            depths[last] := depths[first] + 1;
            links[last] := heads[bucket];
            heads[bucket] := last;
        END LOOP;
        first := first + 1;
    END LOOP;

    RETURN QUERY SELECT h, d FROM unnest(hashes, depths) AS seen(h, d) WHERE d > 0;
END;
$$;

CREATE OR REPLACE FUNCTION public.get_block_ancestors(p_block_hash varchar)
RETURNS SETOF public.block_ancestors_view
LANGUAGE sql STABLE AS $$
    SELECT b.block_hash, b.block_number, w.distance
    FROM public.walk_block_dag(p_block_hash, false) w
    JOIN public.blocks b ON b.block_hash = w.visited_hash
    ORDER BY b.block_hash
$$;

CREATE OR REPLACE FUNCTION public.get_block_descendants(p_block_hash varchar)
RETURNS SETOF public.block_descendants_view
LANGUAGE sql STABLE AS $$
    SELECT b.block_hash, b.block_number, w.distance
    FROM public.walk_block_dag(p_block_hash, true) w
    JOIN public.blocks b ON b.block_hash = w.visited_hash
    ORDER BY b.block_hash
$$;
