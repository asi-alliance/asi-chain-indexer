import asyncio
from contextlib import suppress
from unittest.mock import AsyncMock

import grpc
import pytest

from src.block_finality import watch_block_finality
from src.grpc_node_client import GrpcNodeClient
import DeployServiceV1_pb2 as service


@pytest.mark.asyncio
async def test_hash_rpc_distinguishes_false_from_missing_verdict():
    client = GrpcNodeClient()
    try:
        block_hash = "ab" * 32
        call = AsyncMock(side_effect=[
            service.IsFinalizedResponse(isFinalized=False),
            service.IsFinalizedResponse(isFinalized=True),
            service.IsFinalizedResponse(),
        ])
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
    db = AsyncMock()
    db.get_last_indexed_block.return_value = 100

    async def execute(sql, *args):
        if "SELECT" in sql:
            low, high = args[:2]
            if low == 0 and high == 36:
                return [{"block_number": 20, "block_hash": "old"}]
            assert (low, high) == (37, 100)
            return [{"block_number": 100, "block_hash": "recent"}]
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
    task = asyncio.create_task(watch_block_finality(db, client))
    try:
        await asyncio.wait_for(promoted.wait(), timeout=2)
    finally:
        task.cancel()
        with suppress(asyncio.CancelledError):
            await task
