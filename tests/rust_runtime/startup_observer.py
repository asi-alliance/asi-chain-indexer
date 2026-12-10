"""Extend the local fault observer with controlled initial-height coverage."""
import asyncio
from collections import Counter

import grpc
from aiohttp import web

from observer import Observer, digest, main, wire


class StartupObserver(Observer):
    start_fault = None

    def __init__(self, *args):
        super().__init__(*args)
        self.range_reads = Counter()
        self.detail_reads = Counter()

    async def control(self, request):
        body = await request.json()
        if "read_counts" in body:
            query = body["read_counts"]
            return web.json_response({
                "ranges": self.range_reads[(query["height"], query["height"])],
                "details": self.detail_reads[query["hash"]],
            })
        self.start_fault = body.get("start_fault")
        self.range_reads.clear()
        self.detail_reads.clear()
        return await super().control(request)

    async def getBlock(self, request, context):
        self.detail_reads[request.hash] += 1
        return await super().getBlock(request, context)

    async def getBlocksByHeights(self, request, context):
        first, last = request.startBlockNumber, request.endBlockNumber
        self.range_reads[(first, last)] += 1
        if self.start_fault is None:
            async for row in super().getBlocksByHeights(request, context):
                yield row
            return
        if self.start_fault == "probe_error" and first == last:
            await context.abort(grpc.StatusCode.UNAVAILABLE, "fixture boundary probe unavailable")
        for height in range(first, min(last, self.tip) + 1):
            if self.start_fault == "relocated_hash" and height == 1:
                # Only the range is wrong. The previously committed genesis
                # hash still resolves to its original body at height zero.
                reply = wire.BlockInfoResponse(blockInfo=self.blocks[0].blockInfo)
                reply.blockInfo.blockNumber = height
                yield reply
                continue
            if self.start_fault == "interior_gap" and height == 1:
                continue
            if self.start_fault in ("probe_error", "missing_start") and height < 4:
                continue
            if self.start_fault == "pruned" and height == 4:
                info = wire.BlockPrunedInfo(hash=bytes.fromhex(self.blocks[4].blockInfo.blockHash),
                                            block_height=4, prune_floor=4)
                yield wire.BlockInfoResponse(pruned=info)
            elif (self.start_fault, height) in (("unavailable_start", 3), ("unavailable", 5)):
                info = wire.BlockUnavailableInfo(hash=bytes.fromhex(self.blocks[height].blockInfo.blockHash),
                                                 block_height=height, prune_floor=height - 1)
                yield wire.BlockInfoResponse(unavailable=info)
            else:
                yield wire.BlockInfoResponse(blockInfo=self.blocks[height].blockInfo)
                if self.start_fault == "mixed" and height == 2:
                    sibling = wire.BlockUnavailableInfo(hash=bytes.fromhex(digest("sibling/2")),
                                                        block_height=2, prune_floor=1)
                    yield wire.BlockInfoResponse(unavailable=sibling)


if __name__ == "__main__":
    asyncio.run(main(StartupObserver))
