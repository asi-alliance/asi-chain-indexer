import hashlib

import pytest

from src.addr import public_key_to_asi_address
from src.transfer_reports import (
    ReportUnavailable,
    TransferTracker,
    deploy_events,
    transfer_results,
    wallet_owner,
)
from test_transfer_reports import expr, name, payment

PUBLIC_KEY = (
    "040f035630a5d2199184890b4b6b83440c842da0b6becca539f788f7b35d6e873561"
    "f673cd6ebe2e32236398a86f29dad992e8fba32534734300fcc5104bcfea0e"
)


def deployer_id():
    return {
        "unforgeables": [
            {
                "unf_instance": {
                    "GDeployerIdBody": {"public_key": list(bytes.fromhex(PUBLIC_KEY))}
                }
            }
        ]
    }


def native_payment(raw=42, success=True, sender=None, recipient=None):
    call, reply = payment(raw, success, channel="45", bigint=False)
    call["Comm"]["produces"][0]["data"]["pars"] = [
        expr("GString", "transfer"),
        expr(
            "ETupleBody",
            {
                "ps": [
                    deployer_id() if sender is None else sender,
                    expr("GString", "recipient") if recipient is None else recipient,
                    expr("GInt", raw),
                ]
            },
        ),
        name("12" * 32),
    ]
    return [call, reply]


def native_report(events, errored=False):
    return {
        "deployInfo": {"sig": "test", "errored": errored},
        "report": [{"phase": "REPORT_PHASE_USER", "events": events}],
    }


@pytest.fixture(autouse=True)
def canary_profile(monkeypatch):
    monkeypatch.setattr(
        "src.transfer_reports.settings.node_protocol_profile", "ca-canary"
    )


@pytest.mark.parametrize("raw", [1, 2**53 + 1, 2**63 - 1])
def test_native_transfer_retains_exact_amount_and_participants(raw):
    assert transfer_results(native_report(native_payment(raw))) == [
        {
            "event_index": 0,
            "from_address": public_key_to_asi_address(PUBLIC_KEY),
            "to_address": "recipient",
            "amount": raw,
        }
    ]


def test_slot_custody_uses_canonical_wallet_identity():
    slot = bytes.fromhex("ab" * 32)
    owner = b"\x02\x00\x00\x00\x20" + slot
    identity = (
        "wallet:"
        + hashlib.blake2b(
            b"f1r3fly/rev-stack/wallet/v1" + owner, digest_size=32
        ).hexdigest()
    )
    deposit = transfer_results(
        native_report(native_payment(recipient=name(slot.hex())))
    )
    release = transfer_results(native_report(native_payment(sender=name(slot.hex()))))
    assert deposit[0]["to_address"] == release[0]["from_address"] == identity


def test_compound_owner_flattens_and_sorts_without_deduplicating():
    first, second = deployer_id(), name("ab" * 32)
    tuple_of = lambda *values: expr("ETupleBody", {"ps": list(values)})
    flat = wallet_owner(tuple_of(first, second))
    assert wallet_owner(tuple_of(second, tuple_of(first))) == flat
    assert wallet_owner(tuple_of(first)) == wallet_owner(first)
    assert wallet_owner(tuple_of(first, second, first)) != flat
    assert wallet_owner(tuple_of()) is None
    nested = first
    for _ in range(2000):
        nested = tuple_of(nested)
    assert wallet_owner(nested) == wallet_owner(first)


def test_failures_and_rollback_never_become_transfers():
    events = native_payment(-1, False) + native_payment(10**9, False)
    assert transfer_results(native_report(events)) == []
    assert (
        len(
            [kind for kind, _ in deploy_events(native_report(events)) if kind == "call"]
        )
        == 2
    )
    assert transfer_results(native_report(native_payment(), errored=True)) == []
    assert transfer_results(native_report([])) == []


def test_other_wallet_commands_are_not_transfers():
    events = native_payment()
    events[0]["Comm"]["produces"][0]["data"]["pars"][0] = expr("GString", "balance")
    assert transfer_results(native_report(events)) == []


def test_other_channels_and_legacy_profiles_ignore_native_wallet(monkeypatch):
    events = native_payment()
    events[0]["Comm"]["consume"]["channels"] = [name("46")]
    assert transfer_results(native_report(events)) == []
    for profile in ("classic", "uint256", "cost-accounted-rho"):
        monkeypatch.setattr(
            "src.transfer_reports.settings.node_protocol_profile", profile
        )
        assert transfer_results(native_report(native_payment())) == []


def test_missing_phase_and_malformed_native_arguments_fail_closed():
    report = native_report(native_payment())
    report["report"][0]["phase"] = "REPORT_PHASE_UNSPECIFIED"
    with pytest.raises(ReportUnavailable):
        transfer_results(report)
    report = native_report(native_payment())
    report["report"][0]["events"][0]["Comm"]["produces"][0]["data"]["pars"].pop()
    with pytest.raises(ReportUnavailable):
        transfer_results(report)


def test_pending_native_call_keeps_existing_later_result_correlation():
    call, response = native_payment()
    kind, data = deploy_events(native_report([call]))[0]
    data["id"] = "pending"
    tracker = TransferTracker()
    assert tracker.observe(kind, data) is None
    restored = TransferTracker([data])
    matches = [
        restored.observe(kind, item)
        for kind, item in deploy_events(native_report([response]))
    ]
    assert matches == [(data, True)]


def test_fee_phase_does_not_create_a_user_transfer():
    report = native_report(native_payment())
    report["report"][0]["phase"] = "REPORT_PHASE_PRECHARGE"
    assert transfer_results(report) == []
