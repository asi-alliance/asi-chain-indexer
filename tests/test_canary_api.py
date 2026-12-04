from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from src.grpc_node_client import PROFILE, GrpcNodeClient, _to_dict, common
import CasperMessage_pb2 as models
import DeployServiceV1_pb2 as service

pytestmark = pytest.mark.skipif(PROFILE != "ca-canary", reason="ca-canary wire profile")


def test_canary_uses_signature_identity_and_preserves_parameters():
    fields = models.DeployDataProto.DESCRIPTOR.fields_by_name
    assert fields["parameters"].number == 14
    assert fields["phloPrice"].number == 15
    assert "deployId" not in fields
    assert "authorizationV61" not in fields


@pytest.mark.asyncio
async def test_canary_pending_preserves_der_signature_and_deployer():
    signature = bytes.fromhex("30440220" + "11" * 32 + "0220" + "22" * 32)
    public_key = bytes.fromhex("04" + "33" * 64)
    deploy = models.DeployDataProto(
        sig=signature, deployer=public_key, phloPrice=(1).to_bytes(32, "big"), term="Nil"
    )
    response = service.PendingDeploysResponse(
        payload=common.PendingDeploysResponsePayload(
            deploys=[common.PendingDeployInfo(deploy=deploy)], totalAvailable=1
        )
    )
    client = GrpcNodeClient(node_host="127.0.0.1")
    client.stub = SimpleNamespace(getPendingDeploys=AsyncMock(return_value=response))
    try:
        result = await client.get_pending_deploys()
        assert result["deploys"][0]["sig"] == signature.hex()
        assert result["deploys"][0]["deployer"] == public_key.hex()
        assert result["deploys"][0]["phloPrice"] == 1
    finally:
        await client.close()


def test_canary_missing_transfer_summary_stays_unknown():
    value = _to_dict(common.DeployInfo(phloPrice="1", transfers=[common.TransferInfo()]))
    assert value["transfers"][0]["amountRaw"] is None
