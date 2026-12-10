"""Compare populated service projections on both disposable PostgreSQL databases."""

import asyncio
import hashlib
import json
import time
import urllib.request

import asyncpg
from src.addr import public_key_to_asi_address

from auxiliary_fixture import KEY_A, KEY_B, KEY_C, UNIT, digest

# Wall times originate in independent databases. Epoch/stats/bond numeric IDs are
# local sequences; their epoch, block and validator identities remain in the comparison.
TABLES = {
    "validators": ["updated_at", "created_at"],
    "block_validators": [],
    "validator_bonds": ["id"],
    "epoch_transitions": ["id", "timestamp"],
    "network_stats": ["id", "timestamp"],
    "pending_deploys": ["fetched_at"],
    "native_transfer_result_aliases": [],
    "native_transfer_lifecycle": [],
}


def set_tip(tip):
    body = json.dumps({"tip": tip}).encode()
    request = urllib.request.Request(
        "http://localhost:40453/control",
        data=body,
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=5) as response:
        assert json.load(response)["tip"] == tip


async def wait_ready(conn, tip):
    key = KEY_A if tip == 100 else KEY_C
    async with asyncio.timeout(90):
        while True:
            state = await conn.fetchrow(
                """
                SELECT (SELECT value::int FROM indexer_state WHERE key='last_indexed_block') AS cursor,
                       EXISTS(SELECT FROM validators WHERE public_key=$1 AND status='active'
                              AND last_seen_block=$2) AS validator,
                       EXISTS(SELECT FROM epoch_transitions) AS epoch,
                       EXISTS(SELECT FROM network_stats) AS stats,
                       (SELECT count(*) FROM pending_deploys) AS pending
            """,
                key,
                tip,
            )
            if tuple(state) == (tip, True, True, True, 1 if tip == 100 else 2):
                return
            await asyncio.sleep(0.2)


async def verify(conn, tip):
    roots = [digest(f"block/{h}") for h in (100, 101, 102)]
    sibling = digest("auxiliary/right/101")
    root, left, merge = roots
    final = tip == 102
    rows = await conn.fetch(
        "SELECT public_key,total_stake,status,first_seen_block,last_seen_block,"
        "token_decimals FROM validators"
    )
    validators = {(r[0], int(r[1]), *r[2:]) for r in rows}
    expected = (
        {
            (KEY_A, UNIT, "bonded", 100, 102, 18),
            (KEY_B, UNIT, "inactive", 100, 100, 18),
            (KEY_C, 4 * UNIT, "active", 101, 102, 18),
        }
        if final
        else {
            (KEY_A, 3 * UNIT, "active", 100, 100, 18),
            (KEY_B, UNIT, "bonded", 100, 100, 18),
        }
    )
    assert validators == expected, (validators, expected)
    bonds = [(root, 100, KEY_A, 3 * UNIT), (root, 100, KEY_B, UNIT)]
    justifications = {(root, KEY_A), (root, KEY_B)}
    if final:
        for branch in [left, sibling]:
            bonds.extend(
                [(branch, 101, KEY_A, 2 * UNIT), (branch, 101, KEY_C, 4 * UNIT)]
            )
        bonds.extend([(merge, 102, KEY_A, UNIT), (merge, 102, KEY_C, 4 * UNIT)])
        justifications.update(
            [(left, KEY_A), (sibling, KEY_C), (merge, KEY_A), (merge, KEY_C)]
        )
    recorded = await conn.fetch(
        "SELECT block_hash,block_number,validator_public_key,stake,"
        "token_decimals FROM validator_bonds"
    )
    assert set(map(tuple, recorded)) == {(*b, 18) for b in bonds}, recorded
    members = await conn.fetch(
        "SELECT block_hash,validator_public_key FROM block_validators"
    )
    assert set(map(tuple, members)) == justifications, members
    epochs = await conn.fetch(
        "SELECT epoch_number,start_block,end_block,active_validators,"
        "quarantine_length FROM epoch_transitions"
    )
    assert list(map(tuple, epochs)) == [(5, 100, 119, 1, 30)], epochs
    stats = await conn.fetch(
        "SELECT block_number,total_validators,active_validators,validators_in_quarantine,"
        "consensus_participation,consensus_status FROM network_stats"
    )
    assert list(map(tuple, stats)) == [(100, 2, 1, 1, 75, "healthy")], stats

    pending = await conn.fetch(
        "SELECT sig,deployer,deployer_address,term,timestamp,phlo_price,phlo_limit,"
        "valid_after_block_number,shard_id,sig_algorithm,language,expiration_timestamp,"
        "is_rejected FROM pending_deploys"
    )
    keys = [KEY_A, KEY_C] if final else [KEY_A]
    wanted = {
        (
            digest(f"auxiliary/pending/{i}"),
            k,
            public_key_to_asi_address(k),
            f'@"auxiliary/pending"!({i})',
            1771000002000 + i,
            UNIT + i,
            500 + i,
            99,
            "root",
            "secp256k1",
            "rholang",
            1771000200000 if i else None,
            final and i == 0,
        )
        for i, k in enumerate(keys)
    }
    assert set(map(tuple, pending)) == wanted, pending
    status = json.loads(
        await conn.fetchval(
            "SELECT value FROM indexer_state WHERE key='pending_deploys_status'"
        )
    )
    assert (
        status["nodes"],
        status["reachable"],
        status["count"],
        status["total_available"],
    ) == (1, 1, len(keys), len(keys) + 2), status

    rows = await conn.fetch("""
        SELECT original.block_hash,copy.block_hash,r.block_hash,r.success
        FROM native_transfer_result_aliases a JOIN native_transfer_results r ON r.id=a.result_id
        JOIN native_transfer_calls original ON original.id=r.call_id
        JOIN native_transfer_calls copy ON copy.id=a.call_id
    """)
    assert list(map(tuple, rows)) == (
        [(*sorted([left, sibling]), merge, True)] if final else []
    ), rows
    lifecycle = await conn.fetch(
        "SELECT initiation_block_hash,completion_block_hash,status,"
        "transfer_id,requested_amount FROM native_transfer_lifecycle"
    )
    expected = (
        {
            (min(left, sibling), merge, "completed", 1, str(UNIT)),
            (max(left, sibling), merge, "coalesced", 1, str(UNIT)),
        }
        if final
        else set()
    )
    assert set(map(tuple, lifecycle)) == expected, lifecycle


async def snapshot(conn, tip):
    projection = {}
    async with conn.transaction(isolation="repeatable_read", readonly=True):
        await verify(conn, tip)
        for table, skip in TABLES.items():
            rows = await conn.fetch(
                f'SELECT (to_jsonb(t)-$1::text[])::text COLLATE "C" AS row '
                f"FROM {table} t ORDER BY 1",
                skip,
            )
            blob = "".join(r["row"] + "\n" for r in rows)
            projection[table] = (len(rows), hashlib.sha256(blob.encode()).hexdigest())
            if tip == 102:
                assert rows, table
        first_seen = await conn.fetchval(
            "SELECT fetched_at FROM pending_deploys WHERE sig=$1",
            digest("auxiliary/pending/0"),
        )
    return projection, first_seen


async def check_membership(target, conn, tip):
    seen = 150 if tip <= 200 else 201
    expected = [
        (KEY_A, UNIT, "inactive", 100, 102),
        (KEY_B, 6 * UNIT, "bonded", 100, seen),
        (KEY_C, 2 * UNIT, "active" if tip <= 200 else "bonded", 101, seen),
    ]
    # Header and HTTP membership are separate reads. A request holding header
    # 150 may legitimately see the recovered empty membership after tip moves.
    # Check absence only while the observer still serves the 503.
    sample_height = 150 if tip == 150 else 200
    expected_stats = [] if tip == 150 else [(200, 0, 0, 0, 0, "critical")]
    deadline = time.monotonic() + 90
    first_refresh = None
    while True:
        async with conn.transaction(isolation="repeatable_read", readonly=True):
            cursor = await conn.fetchval(
                "SELECT value::int FROM indexer_state WHERE key='last_indexed_block'"
            )
            members = await conn.fetch(
                "SELECT public_key,total_stake,status,first_seen_block,last_seen_block,updated_at "
                "FROM validators ORDER BY public_key"
            )
            stats = await conn.fetch(
                "SELECT DISTINCT block_number,total_validators,active_validators,validators_in_quarantine,"
                "consensus_participation,consensus_status FROM network_stats "
                "WHERE block_number=$1", sample_height
            )
        rows = [tuple(member)[:-1] for member in members]
        samples = list(map(tuple, stats))
        if tip == 150:
            assert not samples, (target, "consensus row while /api/validators returns 503", samples)
        if cursor == tip and rows == expected and samples == expected_stats:
            if tip != 150:
                return
            # The next maintenance pass can start only after the previous
            # consensus attempt has finished. Hold the 503 across both passes.
            updated = next(member["updated_at"] for member in members if member["public_key"] == KEY_C)
            if first_refresh is not None and updated > first_refresh:
                return
            if first_refresh is None:
                first_refresh = updated
        if time.monotonic() >= deadline:
            raise AssertionError((target, tip, cursor, rows, expected, samples, expected_stats))
        await asyncio.sleep(0.2)


async def main():
    conns = {}
    try:
        for target in ("python", "rust"):
            conns[target] = await asyncpg.connect(
                f"postgresql://indexer:localonly@pg-{target}:5432/asichain"
            )
        first_seen = {}
        for tip in (100, 102):
            set_tip(tip)
            await asyncio.gather(*(wait_ready(conn, tip) for conn in conns.values()))
            outputs = {}
            for target, conn in conns.items():
                output, seen = await snapshot(conn, tip)
                assert (
                    first_seen.setdefault(target, seen) == seen
                ), f"{target} reset pending first-seen time"
                outputs[target] = output
            print(
                json.dumps({"tip": tip, "projections": outputs}, sort_keys=True),
                flush=True,
            )
            assert outputs["python"] == outputs["rust"], outputs
        for tip in (150, 200, 201):
            set_tip(tip)
            await asyncio.gather(*(check_membership(target, conn, tip) for target, conn in conns.items()))
            if tip == 150:
                for target, conn in conns.items():
                    assert not await conn.fetchval(
                        "SELECT EXISTS(SELECT FROM network_stats WHERE block_number=150)"
                    ), f"{target} recorded consensus during the validator outage"
            print(f"Python and Rust validator and consensus projections agree at height {tip}", flush=True)
    finally:
        await asyncio.gather(*(c.close() for c in conns.values()))


if __name__ == "__main__":
    asyncio.run(main())
