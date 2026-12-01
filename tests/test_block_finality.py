import asyncio
from contextlib import suppress
from unittest.mock import AsyncMock

import grpc
import pytest

from src.block_finality import recheck_range, sweep_bounds, watch_block_finality
from src.config import settings
from src.grpc_node_client import GrpcNodeClient
import DeployServiceV1_pb2 as service


class FakeFinalityDB:
    """Small in-memory stand-in for the two SQL statements used by recheck_range."""

    def __init__(self, rows):
        self.rows = sorted(rows, key=lambda row: (row[0], row[1]))
        self.updated = []

    async def execute_raw(self, sql, *args):
        if "SELECT block_number" in sql:
            low, high, after_height, after_hash, limit = args
            if "ORDER BY block_number DESC" in sql:
                candidates = [
                    row
                    for row in self.rows
                    if low <= row[0] <= high
                    and (row[0], row[1]) < (after_height, after_hash)
                ]
                candidates.sort(reverse=True)
            else:
                candidates = [
                    row
                    for row in self.rows
                    if low <= row[0] <= high
                    and (row[0], row[1]) > (after_height, after_hash)
                ]
                candidates.sort()
            return [
                {"block_number": height, "block_hash": block_hash}
                for height, block_hash in candidates[:limit]
            ]
        if "UPDATE blocks" in sql:
            hashes = list(args[0])
            self.updated.extend(hashes)
            return [{"block_hash": block_hash} for block_hash in hashes]
        raise AssertionError(f"unexpected SQL: {sql}")


@pytest.mark.asyncio
async def test_hash_rpc_distinguishes_false_from_missing_verdict():
    client = GrpcNodeClient()
    try:
        block_hash = "ab" * 32
        call = AsyncMock(
            side_effect=[
                service.IsFinalizedResponse(isFinalized=False),
                service.IsFinalizedResponse(isFinalized=True),
                service.IsFinalizedResponse(),
            ]
        )
        client.get_block_availability = AsyncMock(return_value='available')
        client.stub.isFinalized = call
        assert await client.is_block_finalized(block_hash) is False
        assert await client.is_block_finalized(block_hash) is True
        with pytest.raises(grpc.RpcError):
            await client.is_block_finalized(block_hash)
        assert all(args.args[0].hash == block_hash for args in call.await_args_list)
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_recent_hash_progresses_while_historical_rpc_is_stalled():
    history_started = asyncio.Event()
    promoted = asyncio.Event()
    tip = 100
    finalized_height = tip
    recent_first = tip - settings.finality_recent_heights + 1
    history_first = 0

    db = AsyncMock()
    db.get_last_indexed_block.return_value = tip

    async def execute(sql, *args):
        if "next_height" in sql or "INSERT INTO indexer_state" in sql:
            return []
        if "SELECT COUNT(*)" in sql:
            return [{"count": 1}]
        if "SELECT block_number" in sql:
            low, high = args[:2]
            if (low, high) == (history_first, recent_first - 1):
                return [{"block_number": 20, "block_hash": "old"}]
            assert (low, high) == (recent_first, tip)
            return [{"block_number": tip, "block_hash": "recent"}]
        assert "UPDATE blocks" in sql
        assert args == (["recent"],)
        promoted.set()
        return [{"block_hash": "recent"}]

    async def verdict(block_hash):
        if block_hash == "old":
            history_started.set()
            await asyncio.Event().wait()
        await history_started.wait()
        return True

    db.execute_raw.side_effect = execute
    client = AsyncMock()
    client.is_block_finalized.side_effect = verdict
    task = asyncio.create_task(
        watch_block_finality(db, client, finalized_height=lambda: finalized_height)
    )
    try:
        await asyncio.wait_for(promoted.wait(), timeout=2)
    finally:
        task.cancel()
        with suppress(asyncio.CancelledError):
            await task


@pytest.mark.parametrize(
    "tip,finalized_height,recent,want",
    [
        (100, 0, True, (0, 0)),
        (100, 0, False, None),
        (100, 100, False, (0, 100 - settings.finality_recent_heights)),
        (100, 110, True, (101 - settings.finality_recent_heights, 100)),
        (100, None, False, (0, 100 - settings.finality_recent_heights)),
        (100, None, True, (100 - settings.finality_recent_heights + 1, 100)),
        (-1, None, True, None),
    ],
)
def test_sweeps_cover_the_indexed_prefix_below_the_lfb(tip, finalized_height, recent, want):
    assert sweep_bounds(tip, finalized_height, recent=recent) == want


@pytest.mark.asyncio
@pytest.mark.parametrize("descending", [False, True])
async def test_recheck_range_crosses_scan_windows_with_multi_row_updates(descending):
    rows = [(height, f"hash{height:04d}") for height in range(600)]
    db = FakeFinalityDB(rows)
    client = AsyncMock()
    client.is_block_finalized.return_value = True

    totals = {"checked": 0, "confirmed": 0, "updated": 0}
    async for page in recheck_range(
        db, client, 0, 599, batch_size=16, descending=descending
    ):
        assert page.checked <= 16
        totals["checked"] += page.checked
        totals["confirmed"] += page.confirmed
        totals["updated"] += page.updated

    assert totals == {"checked": 600, "confirmed": 600, "updated": 600}
    assert sorted(db.updated) == [f"hash{height:04d}" for height in range(600)]


@pytest.mark.asyncio
async def test_unexpected_hash_error_is_retryable_without_stalling_the_range():
    db = FakeFinalityDB([(1, "a"), (2, "b")])
    client = AsyncMock()
    client.is_block_finalized.side_effect = [RuntimeError("boom"), True]

    pages = [page async for page in recheck_range(db, client, 1, 2, batch_size=16)]

    assert sum(page.checked for page in pages) == 2
    assert sum(page.confirmed for page in pages) == 1
    assert sum(page.unavailable for page in pages) == 1
    assert db.updated == ["b"]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "availability,negative,unknown,unavailable",
    [("available", 1, 0, 0), ("pruned", 1, 0, 0), ("unavailable", 1, 0, 0),
     ("missing", 0, 1, 0), (None, 0, 0, 1)],
)
async def test_negative_verdict_requires_observer_metadata(availability, negative, unknown, unavailable):
    client = GrpcNodeClient()
    client.stub.isFinalized = AsyncMock(return_value=service.IsFinalizedResponse(isFinalized=False))
    client.get_block_availability = AsyncMock(return_value=availability)
    try:
        db = FakeFinalityDB([(3, "aa" * 32)])
        pages = [page async for page in recheck_range(db, client, 3, 3)]
        assert (pages[0].negative, pages[0].unknown, pages[0].unavailable) == (
            negative, unknown, unavailable,
        )
        assert db.updated == []
    finally:
        await client.close()
