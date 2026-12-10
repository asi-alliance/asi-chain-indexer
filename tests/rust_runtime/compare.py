"""Compare complete stable projections in the two disposable benchmark databases."""
import asyncio
import hashlib
import json
import sys

import asyncpg


# Surrogate row numbers and wall-clock write times are local to each fresh database.
TABLES = {
    "blocks": ["created_at"],
    "block_parents": ["created_at"],
    "deployments": ["created_at"],
    "transfers": ["created_at", "id"],
    "native_transfer_calls": [],
    "native_transfer_results": [],
    "native_transfer_result_aliases": [],
    "native_transfer_lifecycle": [],
    "validators": ["updated_at", "created_at"],
    "validator_bonds": ["id", "created_at"],
    "block_validators": ["id", "created_at"],
    "balance_states": ["id", "created_at", "updated_at"],
    "pending_deploys": ["fetched_at"],
    "epoch_transitions": ["id", "timestamp"],
    "network_stats": ["id", "timestamp"],
}


async def snapshot(db, table, skip):
    digest = hashlib.sha256()
    count = 0
    query = f'SELECT (to_jsonb(t)-$1::text[])::text COLLATE "C" AS row FROM {table} t ORDER BY 1'
    async with db.transaction(readonly=True):
        async for record in db.cursor(query, skip, prefetch=256):
            digest.update(record["row"].encode() + b"\n")
            count += 1
    return count, digest.hexdigest()


async def main():
    conns = [await asyncpg.connect(f"postgresql://indexer:localonly@pg-{s}:5432/asichain")
             for s in ("python", "rust")]
    try:
        different = []
        for table, skip in TABLES.items():
            first, second = await asyncio.gather(*(snapshot(c, table, skip) for c in conns))
            print(table, first, second, flush=True)
            if first != second:
                different.append(table)
        for conn in conns:
            counts = await conn.fetchrow("SELECT (SELECT count(*) FROM deployments) AS d, "
                                         "(SELECT count(*) FROM transfers) AS t, "
                                         "(SELECT count(*) FROM native_transfer_results WHERE success) AS r, "
                                         "(SELECT value::int FROM indexer_state WHERE key='last_indexed_block') AS h")
            assert tuple(counts) == tuple(map(int, sys.argv[1:])), counts
        assert not different, different
    finally:
        await asyncio.gather(*(c.close() for c in conns))


if __name__ == "__main__":
    asyncio.run(main())
