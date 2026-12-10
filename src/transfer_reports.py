"""Replay trace API. A locally built extension enables the Rust parser."""

from importlib import import_module

from src import _transfer_reports_python as _reference
from src._transfer_reports_python import (
    TRANSFER_CHANNEL,
    ReplayHistoryGone,
    ReportUnavailable,
)

try:
    _parser = import_module("asi_transfer_reports")
except ModuleNotFoundError as error:
    if error.name != "asi_transfer_reports":
        raise
    _parser = _reference


class TransferTracker(_reference.TransferTracker):
    """Keep the caller-visible state and dispatch matching to the installed parser."""

    if _parser is not _reference:

        def observe(self, kind, data):
            return _parser.observe(self, kind, data)


private_name = _parser.private_name
channel_key = _parser.channel_key
expression = _parser.expression
signed_integer = _parser.signed_integer
deploy_events = _parser.deploy_events
validate_movement = _parser.validate_movement
transfer_results = _parser.transfer_results
block_events = _parser.block_events
trace_events = _parser.trace_events
block_transfers = _parser.block_transfers
