import copy

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer

from src.amounts import MAX_AMOUNT
from src.grpc_node_client import PROFILE, GrpcNodeClient

pytestmark = pytest.mark.skipif(PROFILE != "ca-canary", reason="canary PoS profile")


def snapshot(stake, active=("aa",)):
    return {
        "expr": [
            {
                "ExprTuple": {
                    "data": [
                        {
                            "ExprMap": {
                                "data": {
                                    "aa": {"ExprBigInt": {"data": stake}},
                                    "bb": {"ExprBigInt": {"data": "12"}},
                                }
                            }
                        },
                        {
                            "ExprSet": {
                                "data": [{"ExprBytes": {"data": key}} for key in active]
                            }
                        },
                    ]
                }
            }
        ],
    }


async def read_validators(response, status=200):
    requests = []

    async def explore(request):
        requests.append(await request.json())
        return web.json_response(response, status=status)

    app = web.Application()
    app.router.add_post("/api/explore-deploy", explore)
    async with TestServer(app, host="127.0.0.1") as server:
        client = GrpcNodeClient(node_host="127.0.0.1", http_port=server.port)
        try:
            result = await client.get_active_validators()
        finally:
            await client.close()
    assert len(requests) == 1
    assert '"getBonds"' in requests[0]["term"]
    assert '"getActiveValidators"' in requests[0]["term"]
    return result


@pytest.mark.asyncio
@pytest.mark.parametrize("stake", ["0", str(2**53 + 1), str(MAX_AMOUNT)])
async def test_canary_active_membership_and_exact_stake(stake):
    assert await read_validators(snapshot(stake)) == [
        {"validator": "aa", "stake": int(stake)}
    ]


@pytest.mark.asyncio
async def test_empty_active_set_is_distinct_from_unavailable_snapshot():
    assert await read_validators(snapshot("5", active=())) == []
    assert await read_validators({"expr": []}) is None


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "stake", ["-1", str(MAX_AMOUNT + 1), "1.5", 1.5, True, None, "01"]
)
async def test_invalid_active_stake_is_unavailable(stake):
    assert await read_validators(snapshot(stake)) is None


@pytest.mark.asyncio
@pytest.mark.parametrize("active", [("cc",), ("aa", "aa"), ("",), (None,)])
async def test_inconsistent_active_membership_is_unavailable(active):
    assert await read_validators(snapshot("5", active=active)) is None


@pytest.mark.asyncio
async def test_malformed_or_ambiguous_snapshot_is_unavailable():
    valid = snapshot("5")
    ambiguous = copy.deepcopy(valid)
    ambiguous["expr"] += valid["expr"]
    for response in (
        {},
        {"expr": [None]},
        {"expr": [{"ExprTuple": {"data": []}}]},
        ambiguous,
    ):
        assert await read_validators(response) is None


@pytest.mark.asyncio
@pytest.mark.parametrize("status", [410, 422, 503])
async def test_unavailable_state_or_execution_does_not_report_empty_membership(status):
    assert await read_validators({"error": "unavailable"}, status=status) is None
