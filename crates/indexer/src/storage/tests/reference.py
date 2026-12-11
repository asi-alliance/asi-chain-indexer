"""Emit Python/PostgreSQL observations for the standalone Rust compatibility test.

This helper belongs to the upstream asi-chain-indexer Python test environment
and is not used by this repository's CI. Run it from an asi-chain-indexer
checkout with TEST_DATABASE_URL pointing to a local admin database. The test
creates and removes its own database. Pass the resulting file to the Rust
storage test with INDEXER_STORAGE_REFERENCE_FIXTURE.
"""
import asyncio
import copy
import json
import os
import sys
import uuid
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock
from urllib.parse import urlsplit, urlunsplit

import asyncpg
from src import block_indexer, native_transfers
try:
    from src import _transfer_reports_python as reference
except ImportError:
    from src import transfer_reports as reference
from src.addr import public_key_to_asi_address
from src.amounts import MAX_AMOUNT
from src.database import Database

ROOT = Path(os.environ.get("INDEXER_REFERENCE_ROOT", "/app"))
sys.path.insert(0, str(ROOT / "tests"))
from test_transfer_reports import expr, payment, report  # noqa: E402

PK = "04" + "11" * 64
ADDRESS = public_key_to_asi_address(PK)
TABLES = {
    "blocks": ["created_at"],
    "block_heights": [],
    "block_parents": ["created_at"],
    "deployments": ["created_at"],
    "native_transfer_calls": [],
    "native_transfer_results": [],
    "native_transfer_result_aliases": [],
    "transfers": ["id", "created_at"],
    "balance_states": ["id", "updated_at"],
    "block_validators": [],
    "validator_bonds": ["id"],
    "validators": ["updated_at", "created_at"],
}


def cases():
    steps = []

    def add(block_hash, parent, entries=(), *, height=1, **fields):
        parents = parent if isinstance(parent, list) else [parent] if parent else []
        info = dict(blockNumber=height, blockHash=block_hash, parentsHashList=parents,
                    timestamp=123000 + height, sender=PK, justifications=[{"validator": PK}],
                    isFinalized=False, blockSize="333", **fields)
        details = {"blockInfo": info, "deploys": []}
        reports = []
        for sig, segment in entries:
            segment = copy.deepcopy(segment)
            segment["deployInfo"]["sig"] = sig
            details["deploys"].append(dict(segment["deployInfo"], timestamp=1000,
                                          phloPrice=MAX_AMOUNT, deployer=PK, term="Nil"))
            reports.append(segment)
        wire = {"type": "block-traces-report", "report": {"blockInfo": info, "deploys": reports}}
        step = {"block": details, "wire": json.dumps(wire)}
        steps.append(step)
        return step

    genesis = add("genesis", None, [("vaults", report([]))], height=0,
                  bonds=[{"validator": PK, "stake":2**170}])
    genesis["block"]["deploys"][0]["term"] = (
        f'initVault!(*vault, addr, initialBalance) match [("{ADDRESS}",1n),("{ADDRESS}",1n)] {{ vaults =>'
    )
    for raw in [-(1 << 511), -1, 0, 1, (1 << 64), MAX_AMOUNT, MAX_AMOUNT + 1]:
        for as_bigint in (True, False):
            for success in (True, False):
                sig = f"amount-{len(steps)}"
                add(sig, "genesis", [(sig, report(payment(raw, success, bigint=as_bigint)))])
    for key in [{"z":"é\u007f🌏","a":[2**200,True,None]}, {}, {"float":1e-7}, {"float":1e20}]:
        events = payment(555)
        events[0]["Comm"]["produces"][0]["data"]["pars"][5] = key
        events[1]["Produce"]["channel"] = key
        name = f"channel-{len(steps)}"
        step = add(name, "genesis", [(name, report(events))])
        step["wire"] = step["wire"].replace("1e-07", "0.00000010").replace("1e+20", "1.0000e20")
    events = payment(7)
    for branch in ("left", "right", "third"):
        add(branch, "genesis", [("shared", report(events[:1]))])
    add("sibling", "genesis", [("sibling-result", report(events[1:]))])
    add("completed", "left", [("finish", report(events[1:]))], height=2)
    add("merged", ["right", "completed"], height=3)
    add("merged-third", ["merged", "third"], height=4)
    add("repeat-result", "merged-third", [("repeat", report(events[1:]))], height=5)
    add("different", "genesis", [("shared", report(payment(8)[:1]))])
    add("ambiguous", ["left","different"], [("conflict", report(events[1:]))], height=2)
    add("merge-first", ["left","right"], [("merge-finish", report(events[1:]))], height=2)
    add("overlap", "genesis", [("overlap", report(events[:1] * 2))])
    zero = payment(0)
    add("zero", "genesis", [("zero", report(zero))])
    malformed = payment(4)
    malformed[1]["Produce"]["data"] = {"pars":[expr("GString", "invalid result")]}
    add("malformed", "genesis", [("malformed", report(malformed))])
    malformed = payment(2, False)
    malformed[0]["Comm"]["produces"][0]["data"]["pars"][0] = expr("GString", 7)
    add("invalid-source-type", "genesis", [("invalid-source-type", report(malformed))])
    phases = report(events)
    phases["deployInfo"]["errored"] = True
    add("rolled-back", "genesis", [("rolled-back", phases)])
    for phase in ("REPORT_PHASE_PRECHARGE", "REPORT_PHASE_REFUND"):
        segment = {"deployInfo":{},"report":[{"phase":phase,"events":events[1:]}]}
        add("fee-complete-" + phase, "left", [(phase,segment)], height=2)
    add("unknown-phase", "genesis", [("unknown", {"deployInfo":{}, "report":[{"phase":"unknown","events":[]} ]})])
    add("unmarked", "genesis", [("unmarked", {"deployInfo":{}, "report":[{"phase":"REPORT_PHASE_UNSPECIFIED","events":events}]})])
    wrong = add("wrong-hash", "genesis", [("mismatch",report(events))])
    wrong["wire"] = wrong["wire"].replace('"blockHash": "wrong-hash"', '"blockHash": "other"')
    for count in (1, 2):
        add(f"two-deploys-{count}", "genesis",
            [(f"caller-{count}",report(events[:1])), (f"responder-{count}",report(events[1:] * count))])
    refreshed = copy.deepcopy(steps[0])
    refreshed["block"]["blockInfo"]["isFinalized"] = True
    steps.extend([refreshed,copy.deepcopy(steps[0])])
    return steps


async def generate():
    url = os.environ["TEST_DATABASE_URL"]
    parsed = urlsplit(url)
    assert parsed.hostname in {"localhost","127.0.0.1","::1"}
    name = "indexer_reference_" + uuid.uuid4().hex
    test_url = urlunsplit(parsed._replace(path="/" + name))
    admin = await asyncpg.connect(url)
    await admin.execute(f"CREATE DATABASE {name}")
    db = Database(test_url)
    try:
        conn = await asyncpg.connect(test_url)
        try:
            for file in sorted((ROOT / "migrations").glob("[0-9][0-9][0-9]_*.sql")):
                await conn.execute(file.read_text())
            await db.connect()
            block_indexer.db = db
            block_indexer.settings.native_token_decimals = 18
            block_indexer.settings.enable_asi_transfer_extraction = True
            block_indexer.settings.start_from_block = 0
            native_transfers.TransferTracker = reference.TransferTracker
            indexer = block_indexer.BlockIndexer()
            indexer.client = SimpleNamespace()
            steps = cases()
            for s in steps:
                async def replay(block_hash, deploy_ids, priority=0):
                    return reference.trace_events(s["wire"],block_hash,deploy_ids)
                indexer.client.get_block_events = AsyncMock(side_effect=replay)
                try:
                    await indexer._index_block(copy.deepcopy(s["block"]))
                    s["accepted"] = True
                except Exception as exc:
                    s["accepted"] = False
                    s["error"] = type(exc).__name__
            tables = {}
            for table, skip in TABLES.items():
                omit = ",".join("'" + k + "'" for k in skip)
                row = f"to_jsonb(t) - ARRAY[{omit}]::text[]"
                query = f"SELECT ({row})::text FROM {table} t ORDER BY ({row})::text COLLATE \"C\""
                rows = await conn.fetch(query)
                tables[table] = {"skip": skip, "rows": [r[0] for r in rows]}
            output = {"steps": steps, "tables": tables}
            Path(sys.argv[1]).write_text(json.dumps(output, separators=(",",":")), encoding="utf-8")
            print(f"{sum(s['accepted'] for s in steps)} accepted / {len(steps)} cases; "
                  f"{sum(len(t['rows']) for t in tables.values())} rows across {len(tables)} tables")
        finally:
            await db.disconnect()
            await conn.close()
    finally:
        await admin.execute(f"DROP DATABASE {name}")
        await admin.close()


if __name__ == "__main__":
    asyncio.run(generate())
