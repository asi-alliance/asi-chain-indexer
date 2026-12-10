"""Deterministic local observer for whole-indexer differential tests."""
import argparse
import asyncio
import hashlib
import json
from pathlib import Path
import sys
import tempfile

import grpc
from aiohttp import web
from src.grpc_node_client import common, svc
import DeployServiceV1_pb2 as wire

sys.path.insert(0, "/app/tests")
from test_transfer_reports import payment, report


def digest(value):
    return hashlib.sha256(value.encode()).hexdigest()


class Observer(svc.DeployServiceServicer):
    def __init__(self, blocks, deploys, payments, directory):
        self.by_hash = {}
        self.blocks = []
        self.directory = Path(directory)
        self.tip = 0
        self.retry_height = None
        self.retry_hash = None
        self.gone_height = None
        self.sibling = None
        self.pending = False
        self.fault_scenario = False
        self.auxiliary = None
        self.traces = {}
        self.key = "04" + "12" * 64
        total = 0
        fingerprint = hashlib.sha256()
        for height in range(blocks + 1):
            count = 0 if height == 0 else deploys // blocks + int(height <= deploys % blocks)
            block_hash = digest(f"block/{height}")
            info = common.LightBlockInfo(
                blockHash=block_hash, blockNumber=height, sender=self.key,
                seqNum=height, postStateHash=digest(f"state/{height}"),
                parentsHashList=[digest(f"block/{height - 1}")] if height else [],
                version=1, sigAlgorithm="secp256k1", shardId="root",
                timestamp=1771000000000 + 1000 * height, blockSize="435",
                isFinalized=True, deployCount=count,
            )
            body = common.BlockInfo(blockInfo=info)
            with (self.directory / block_hash).open("w") as out:
                out.write('{"type":"block-traces-report","report":{"blockInfo":{"blockHash":')
                out.write(json.dumps(block_hash) + '},"deploys":[')
                for j in range(count):
                    sig = digest(f"deploy/{total}")
                    body.deploys.add(sig=sig, deployer=self.key, term='@"runtime/parity"!(1)',
                                     timestamp=info.timestamp + j, phloPrice="3", cost=21,
                                     phloLimit=500, sigAlgorithm="secp256k1")
                    events = []
                    for k in range(payments):
                        events.extend(payment((1 << 80) + total * payments + k,
                                              ret=digest(f"return/{total}/{k}")))
                    entry = report(events)
                    entry["deployInfo"]["sig"] = sig
                    if j:
                        out.write(",")
                    json.dump(entry, out, separators=(",", ":"))
                    total += 1
                out.write("]}}")
            fingerprint.update(hashlib.sha256(body.SerializeToString(deterministic=True)).digest())
            with (self.directory / block_hash).open("rb") as trace:
                fingerprint.update(hashlib.file_digest(trace, "sha256").digest())
            self.by_hash[block_hash] = body
            self.blocks.append(body)
        self.fixture_sha256 = fingerprint.hexdigest()
        self.height = blocks

    def enable_fault_scenario(self):
        if self.fault_scenario:
            return
        if self.height < 5:
            raise ValueError("the fault scenario requires at least five heights")
        # A missing sibling at height 2 becomes a parent of height 3.
        self.blocks[3].blockInfo.parentsHashList.append(digest("sibling/2"))
        # This second block at height 3 is discoverable only by traversing the
        # height-4 child's parents. Give it a distinct deploy and replay trace.
        hidden = common.BlockInfo()
        hidden.CopyFrom(self.blocks[3])
        hidden_hash = digest("hidden/3")
        info = hidden.blockInfo
        info.blockHash = hidden_hash
        del info.parentsHashList[:]
        info.parentsHashList.append(self.blocks[2].blockInfo.blockHash)
        del hidden.deploys[:]
        info.deployCount = 1
        sig = digest("hidden/deploy")
        hidden.deploys.add(sig=sig, deployer=self.key, term='@"runtime/fork"!(1)',
                           timestamp=info.timestamp + 100, phloPrice="3", cost=21,
                           phloLimit=500, sigAlgorithm="secp256k1")
        entry = report(payment(999, ret=digest("hidden/return")))
        entry["deployInfo"]["sig"] = sig
        trace = {"type":"block-traces-report","report":{
            "blockInfo":{"blockHash":hidden_hash},"deploys":[entry]}}
        (self.directory / hidden_hash).write_text(json.dumps(trace), encoding="utf-8")
        self.by_hash[hidden_hash] = hidden
        self.blocks[4].blockInfo.parentsHashList.append(hidden_hash)
        self.fault_scenario = True

    async def status(self, request, context):
        return wire.StatusResponse(status=common.Status(
            address="rnode://abcdef@fixture:40400", networkId="local", shardId="root",
            minPhloPrice="1", nativeTokenName="ASI", nativeTokenSymbol="ASI",
            nativeTokenDecimals=18, isReady=True))

    async def lastFinalizedBlock(self, request, context):
        return wire.LastFinalizedBlockResponse(blockInfo=self.blocks[self.tip])

    async def getBlock(self, request, context):
        return wire.BlockResponse(blockInfo=self.by_hash[request.hash])

    async def getBlocksByHeights(self, request, context):
        for h in range(request.startBlockNumber, min(self.tip, request.endBlockNumber) + 1):
            yield wire.BlockInfoResponse(blockInfo=self.blocks[h].blockInfo)
            if self.auxiliary and h == 101:
                yield wire.BlockInfoResponse(blockInfo=self.auxiliary.sibling.blockInfo)
            if h == 2 and self.sibling and request.include_missing:
                cls = {"pruned": wire.BlockPrunedInfo, "unavailable": wire.BlockUnavailableInfo}[self.sibling]
                marker = cls(hash=bytes.fromhex(digest("sibling/2")), block_height=h,
                             prune_floor=h if self.sibling == "pruned" else -1)
                yield wire.BlockInfoResponse(**{self.sibling: marker})

    async def getPendingDeploys(self, request, context):
        if self.auxiliary:
            return self.auxiliary.pending(self.tip, request)
        payload = common.PendingDeploysResponsePayload()
        if self.pending and (not request.deployerPubkey or request.deployerPubkey == bytes.fromhex(self.key)):
            item = payload.deploys.add(isRejected=True)
            item.deploy.sig = bytes.fromhex(digest("pending"))
            item.deploy.deployer = bytes.fromhex(self.key)
            item.deploy.term = '@"runtime/pending"!(1)'
            item.deploy.timestamp = 1771000002000
            item.deploy.phloLimit = 500
            item.deploy.phloPrice = (2**80 + 17).to_bytes(32, "big")
            item.deploy.sigAlgorithm = "secp256k1"
            payload.totalAvailable = 3
        return wire.PendingDeploysResponse(payload=payload)

    async def availability(self, request):
        key = request.match_info["block_hash"]
        if key == digest("sibling/2") and self.sibling:
            return web.json_response({"error": f"block_{self.sibling}"},
                                     status=410 if self.sibling == "pruned" else 503)
        if key in self.by_hash:
            return web.json_response({"blockHash": key})
        return web.json_response({"error": "block_not_found"}, status=404)

    async def isFinalized(self, request, context):
        return wire.IsFinalizedResponse(isFinalized=request.hash in self.by_hash)

    async def showMainChain(self, request, context):
        for h in reversed(range(max(0, self.tip-request.depth+1), self.tip+1)):
            yield wire.BlockInfoResponse(blockInfo=self.blocks[h].blockInfo)

    async def trace(self, request):
        key = request.query["blockHash"]
        if key not in self.by_hash:
            raise web.HTTPNotFound()
        if self.fault_scenario:
            self.traces[key] = self.traces.get(key, 0) + 1
        if self.by_hash[key].blockInfo.blockNumber == self.gone_height:
            raise web.HTTPGone()
        if self.by_hash[key].blockInfo.blockNumber == self.retry_height or key == self.retry_hash:
            raise web.HTTPServiceUnavailable()
        return web.FileResponse(self.directory / key, headers={"Content-Type": "application/json"})

    async def control(self, request):
        values = await request.json()
        if values.get("scenario") == "sync_faults":
            self.enable_fault_scenario()
        if values.get("scenario") == "auxiliary" and self.auxiliary is None:
            from auxiliary_fixture import AuxiliaryFixture
            self.auxiliary = AuxiliaryFixture(self)
        self.tip = min(self.height, max(0, int(values["tip"])))
        self.retry_height = values.get("retry")
        self.retry_hash = values.get("retry_hash")
        self.gone_height = values.get("gone")
        if "sibling" in values:
            self.sibling = values["sibling"]
        if "pending" in values:
            self.pending = values["pending"]
        return web.json_response({"tip": self.tip, "retry": self.retry_height})


async def main(observer_type=Observer):
    parser = argparse.ArgumentParser()
    for arg, default in [("blocks", 20), ("deploys", 1000), ("payments", 50)]:
        parser.add_argument("--"+arg, type=int, default=default)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        node = observer_type(args.blocks, args.deploys, args.payments, work)
        server = grpc.aio.server()
        svc.add_DeployServiceServicer_to_server(node, server)
        server.add_insecure_port("[::]:40452")
        await server.start()
        app = web.Application()
        app.router.add_get("/reporting/trace", node.trace)
        app.router.add_post("/control", node.control)
        async def status(request):
            return web.json_response({"height": node.height, "tip": node.tip, "traces": node.traces,
                                      "fixture_sha256": node.fixture_sha256})
        async def validators(request):
            if node.auxiliary:
                return web.json_response({"validators": node.auxiliary.active(node.tip)})
            return web.json_response({"validators": []})
        async def epoch(request):
            if node.auxiliary:
                return web.json_response({"currentEpoch": node.tip // 20, "epochLength": 20,
                                          "quarantineLength": 30, "blocksUntilNextEpoch": 20 - node.tip % 20})
            return web.json_response({"currentEpoch": 0, "epochLength": 10000, "quarantineLength": 50000,
                                      "blocksUntilNextEpoch": 10000-node.tip})
        async def coverage(request):
            return web.json_response({"pruneFloor": 0})
        app.router.add_get("/ready", status)
        app.router.add_get("/api/block/{block_hash}", node.availability)
        app.router.add_get("/api/validators", validators)
        app.router.add_get("/api/epoch", epoch)
        app.router.add_get("/api/blocks/1/1", coverage)
        runner = web.AppRunner(app)
        await runner.setup()
        await web.TCPSite(runner,"0.0.0.0",40453).start()
        print(f"Fixture ready: {args.blocks} blocks, {args.deploys} deploys, {args.payments} payments/deploy", flush=True)
        await server.wait_for_termination()


if __name__ == "__main__":
    asyncio.run(main())
