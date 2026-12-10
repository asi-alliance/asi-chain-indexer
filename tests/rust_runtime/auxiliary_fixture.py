"""Validator churn and outages, empty consensus snapshots, a DAG merge and pending deploys."""

import hashlib
import json

from aiohttp import web
from src.grpc_node_client import common
import DeployServiceV1_pb2 as wire


def digest(value):
    return hashlib.sha256(value.encode()).hexdigest()


KEY_A, KEY_B, KEY_C = ("04" + octet * 64 for octet in ("12", "23", "34"))
UNIT = 2**80 + 17


class AuxiliaryFixture:
    def __init__(self, node):
        from test_transfer_reports import payment, report

        if node.height != 201:
            raise ValueError(
                "the auxiliary scenario requires exactly 201 fixture heights"
            )
        left, merge = node.blocks[101:103]
        self.sibling = common.BlockInfo()
        self.sibling.CopyFrom(left)
        self.sibling.blockInfo.blockHash = digest("auxiliary/right/101")
        node.by_hash[self.sibling.blockInfo.blockHash] = self.sibling
        merge.blockInfo.parentsHashList.append(self.sibling.blockInfo.blockHash)
        calls = payment(UNIT, ret=digest("auxiliary/return"))
        entries = [
            (
                node.blocks[100],
                [(KEY_A, 3 * UNIT), (KEY_B, UNIT)],
                [KEY_A, KEY_B],
                None,
                [],
            ),
            (
                left,
                [(KEY_A, 2 * UNIT), (KEY_C, 4 * UNIT)],
                [KEY_A],
                "initiate",
                calls[:1],
            ),
            (
                self.sibling,
                [(KEY_A, 2 * UNIT), (KEY_C, 4 * UNIT)],
                [KEY_C],
                "initiate",
                calls[:1],
            ),
            (
                merge,
                [(KEY_A, UNIT), (KEY_C, 4 * UNIT)],
                [KEY_A, KEY_C],
                "finish",
                calls[1:],
            ),
            # C's stake decreases while membership is unreachable. The block
            # writer only takes the greatest historical stake, so observing the
            # lower value requires a successful validator maintenance pass.
            (node.blocks[150], [(KEY_B, 6 * UNIT), (KEY_C, 2 * UNIT)], [], None, []),
            # Height 200 has neither bonds nor active members. At 201 bonds
            # return while the successful active membership remains empty.
            (node.blocks[201], [(KEY_B, 6 * UNIT), (KEY_C, 2 * UNIT)], [], None, []),
        ]
        for body, bonds, justifications, label, events in entries:
            info = body.blockInfo
            for key, raw in bonds:
                info.bonds.add(validator=key, stake=str(raw))
            for key in justifications:
                info.justifications.add(
                    validator=key, latestBlockHash=info.parentsHashList[0]
                )
            del body.deploys[:]
            info.deployCount = int(label is not None)
            if label:
                sig = digest("auxiliary/" + label)
                body.deploys.add(
                    sig=sig,
                    deployer=KEY_A,
                    term="Nil",
                    timestamp=info.timestamp,
                    phloPrice="3",
                    cost=21,
                    phloLimit=500,
                    sigAlgorithm="secp256k1",
                )
                entry = report(events)
                entry["deployInfo"]["sig"] = sig
                trace = {
                    "type": "block-traces-report",
                    "report": {
                        "blockInfo": {"blockHash": info.blockHash},
                        "deploys": [entry],
                    },
                }
                (node.directory / info.blockHash).write_text(
                    json.dumps(trace), encoding="utf-8"
                )

    @staticmethod
    def active(tip):
        if tip == 150:
            raise web.HTTPServiceUnavailable(text="fixture validator membership unavailable")
        if tip >= 200:
            return []
        key, weight = (KEY_A, 3) if tip == 100 else (KEY_C, 4)
        return [{"publicKey": key, "stake": str(weight * UNIT)}]

    @staticmethod
    def pending(tip, request):
        payload = common.PendingDeploysResponsePayload()
        signers = [KEY_A] if tip == 100 else [KEY_A, KEY_C]
        for index, key in enumerate(signers):
            if request.deployerPubkey and request.deployerPubkey != bytes.fromhex(key):
                continue
            item = payload.deploys.add(isRejected=tip > 100 and index == 0)
            item.deploy.sig = bytes.fromhex(digest(f"auxiliary/pending/{index}"))
            item.deploy.deployer = bytes.fromhex(key)
            item.deploy.term = f'@"auxiliary/pending"!({index})'
            item.deploy.timestamp = 1771000002000 + index
            item.deploy.phloLimit = 500 + index
            item.deploy.phloPrice = (UNIT + index).to_bytes(32, "big")
            item.deploy.sigAlgorithm = "secp256k1"
            item.deploy.validAfterBlockNumber = 99
            item.deploy.shardId = "root"
            item.deploy.language = "rholang"
            item.deploy.expirationTimestamp = 1771000200000 if index else 0
        # The real RPC caps the returned buffer and reports the pre-cap count separately.
        payload.totalAvailable = len(payload.deploys) + 2
        return wire.PendingDeploysResponse(payload=payload)
