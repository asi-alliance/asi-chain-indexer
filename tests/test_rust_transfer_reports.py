"""Differential checks for the optional native replay parser."""

import json
import pickle

import pytest

from src import _transfer_reports_python as reference
from test_transfer_reports import expr, payment, report

native = pytest.importorskip("asi_transfer_reports", exc_type=ModuleNotFoundError)


def outcome(fn, *args):
    try:
        return ("ok", fn(*args))
    except Exception as error:
        return ("error", type(error), str(error))


@pytest.mark.parametrize("raw", [-(1 << 271), -1, 0, 1, (1 << 256) - 1, 1 << 256])
@pytest.mark.parametrize("bigint", [True, False])
def test_same_observations_and_movements(raw, bigint):
    deployment = report(
        payment(raw, bigint=bigint) + payment(raw, False, bigint=bigint)
    )
    block = {"blockInfo": {"blockHash": "hash"}, "deploys": [deployment]}
    body = json.dumps({"type": "block-traces-report", "report": block}).encode()
    for name, args in (
        ("trace_events", (body, "hash", ["test"])),
        ("block_events", (block, "hash", ["test"])),
        ("block_transfers", (block, "hash", ["test"])),
        ("transfer_results", (deployment,)),
        ("deploy_events", (deployment,)),
    ):
        assert outcome(getattr(native, name), *args) == outcome(
            getattr(reference, name), *args
        )


def test_same_errors_and_unusual_channels():
    deployment = report(payment())
    block = {"blockInfo": {"blockHash": "hash"}, "deploys": [deployment]}
    for ids in ([], ["other"], ["test", "test"]):
        assert outcome(native.block_events, block, "hash", ids) == outcome(
            reference.block_events, block, "hash", ids
        )
    for channel in (
        None,
        {},
        {"z": "é/\u007f", "a": [False, 1 << 256]},
        expr("GString", "public"),
    ):
        assert native.channel_key(channel) == reference.channel_key(channel)
    for body in (b"", b"[]", b"{}", b"null", b'{"type": "unexpected"}'):
        assert outcome(native.trace_events, body, "hash", []) == outcome(
            reference.trace_events, body, "hash", []
        )
    assert pickle.loads(pickle.dumps(native.trace_events)) is native.trace_events


def test_missing_deploys_is_not_an_empty_ledger():
    block = {"blockInfo": {"blockHash": "hash"}}
    for parser in (reference, native):
        assert parser.block_events(block, "hash", []) == []
        with pytest.raises(KeyError, match="deploys"):
            parser.block_transfers(block, "hash", [])


def test_tracker_state_and_result_match_after_every_event():
    from src.transfer_reports import TransferTracker

    trackers = (reference.TransferTracker(), TransferTracker())
    events = reference.deploy_events(report(payment() + payment(-1, success=False)))
    for kind, data in events:
        if kind == "call":
            data = {**data, "id": data["event_index"]}
        a, b = (tracker.observe(kind, data) for tracker in trackers)
        assert a == b
        assert vars(trackers[0]) == vars(trackers[1])


def test_wire_decode_uses_no_python_json_calls(monkeypatch):
    deployment = report(payment((1 << 256) - 1) + payment(-3, success=False))
    data = {
        "blockInfo": {"blockHash": "hash", "blockNumber": 42},
        "deploys": [deployment],
        "systemDeploys": [],
        "postStateHash": "test",
    }
    body = json.dumps({"type": "block-traces-report", "report": data}).encode()
    expected = reference.trace_events(body, "hash", ["test"])

    def unexpected(*args, **kwargs):
        raise AssertionError("the node's wire format should use the native decoder")

    with monkeypatch.context() as patch:
        patch.setattr(json, "loads", unexpected)
        patch.setattr(json, "dumps", unexpected)
        actual = native.trace_events(body, "hash", ["test"])
    assert actual == expected


@pytest.mark.parametrize(
    "channel",
    [
        {"z": [True, None, "two words"], "a": {"b": 3, "a": "x"}},
        {"return": "é\u007f"},
        {"return": 1.25},
        {"return": 1 << 240},
    ],
)
def test_wire_channel_keys_and_response_objects(channel):
    events = payment(1)
    events[0]["Comm"]["produces"][0]["data"]["pars"][5] = channel
    events[1]["Produce"]["channel"] = channel
    events[1]["Produce"]["data"]["pars"] = [{"custom": channel}]
    block = {"blockInfo": {"blockHash": "hash"}, "deploys": [report(events)]}
    body = json.dumps({"type": "block-traces-report", "report": block}).encode()
    expected = reference.trace_events(body, "hash", ["test"])
    assert native.trace_events(body, "hash", ["test"]) == expected


def test_late_invalid_deploy_keeps_error_precedence():
    first = report(payment(1))
    first["report"][0]["phase"] = "unknown"
    block = {"blockInfo": {"blockHash": "hash"}, "deploys": [first, report([])]}
    body = json.dumps({"type": "block-traces-report", "report": block}).encode()
    args = (body, "hash", ["test", "other"])
    expected = outcome(reference.trace_events, *args)
    assert expected[0] == "error" and "order mismatch" in expected[2]
    assert outcome(native.trace_events, *args) == expected
