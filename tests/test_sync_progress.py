from contextlib import asynccontextmanager
from unittest.mock import AsyncMock

import pytest

from src.models import BalanceState, Block, Deployment, Transfer, ValidatorBond
from src.block_indexer import BlockIndexer
from src.block_coverage import BlocksByHeightPage
from src.sync_progress import BlockBatchProgress
from src.transfer_reports import ReportUnavailable
from test_node_exact_api import BLOCK_HASH, node_api


def test_block_hash_is_the_only_block_primary_key() -> None:
    primary_key_columns = Block.__table__.primary_key.columns
    primary_keys = {column.name for column in primary_key_columns}

    assert primary_keys == {"block_hash"}
    assert Block.__table__.c.block_number.unique is not True


def test_child_tables_use_block_hash_for_block_identity() -> None:
    for model in (Deployment, Transfer, ValidatorBond, BalanceState):
        assert "block_hash" in model.__table__.c
        block_hash_targets = {
            foreign_key.target_fullname
            for foreign_key in model.__table__.c.block_hash.foreign_keys
        }
        assert block_hash_targets == {"blocks.block_hash"}
        assert not model.__table__.c.block_number.foreign_keys


def test_progress_accepts_multiple_siblings_at_one_height() -> None:
    progress = BlockBatchProgress(10, 12)
    progress.mark_seen(10)
    progress.mark_seen(10)
    progress.mark_seen(11)
    progress.mark_seen(12)

    assert progress.last_completed_height == 12


def test_progress_stops_before_a_missing_height() -> None:
    progress = BlockBatchProgress(10, 12)
    progress.mark_seen(10)
    progress.mark_seen(12)

    assert progress.last_completed_height == 10


def test_failed_sibling_blocks_progress_at_its_height() -> None:
    progress = BlockBatchProgress(10, 12)
    progress.mark_seen(10)
    progress.mark_failed(10)
    progress.mark_seen(11)
    progress.mark_seen(12)

    assert progress.last_completed_height == 9


class FakeSession:
    async def scalar(self, _statement: object) -> int:
        return 1


@pytest.mark.asyncio
@pytest.mark.parametrize("details,reason", [
    (None, "Node did not return the requested ancestor"),
    ({"blockInfo": {"blockHash": "different"}}, "Node did not return the requested ancestor"),
    ({"blockInfo": {"blockHash": "parent", "blockNumber": 0}}, "Invalid ancestry"),
    ({"blockInfo": {"blockHash": "parent", "blockNumber": 3, "parentsHashList": ["child"]}},
     "Invalid ancestry"),
    ({"blockInfo": {"blockHash": "parent", "blockNumber": 1, "parentsHashList": ["root"],
                    "deployCount": 1}, "deploys": []}, "Incomplete deployment data"),
])
async def test_recovery_rejects_unavailable_or_inconsistent_ancestor(details, reason, monkeypatch):
    monkeypatch.setattr("src.block_indexer.db", FakeDatabase())
    monkeypatch.setattr(FakeSession, "scalar", AsyncMock(return_value=None))
    indexer = BlockIndexer()
    indexer.client = AsyncMock()
    indexer.client.get_block_details.return_value = details
    indexer._process_block = AsyncMock()
    with pytest.raises(ReportUnavailable, match=f"^{reason}"):
        await indexer._visit_recovery_block([("child", 4, False), ("parent", 3, False)], {})
    indexer._process_block.assert_not_awaited()
    indexer.client.get_block_events.assert_not_awaited()


@pytest.mark.asyncio
async def test_recovery_preserves_read_error_if_checkpoint_also_fails(monkeypatch):
    indexer = BlockIndexer()
    indexer._visit_recovery_block = AsyncMock(side_effect=ReportUnavailable("missing ancestor"))
    save = AsyncMock(side_effect=ConnectionError("database unavailable"))
    monkeypatch.setattr("src.block_indexer.db.save_recovery_path", save)
    path = [("child", 4, False)]
    with pytest.raises(ReportUnavailable, match="missing ancestor"):
        await indexer._recover_path(path, iter(range(1)))
    save.assert_awaited_once_with(path)


class FakeDatabase:
    def __init__(self) -> None:
        self.last_indexed = 9
        self.set_calls: list[int] = []
        self.coverage: dict = {}

    async def get_recovery_path(self):
        return []

    async def get_last_indexed_block(self) -> int:
        return self.last_indexed

    async def set_last_indexed_block(self, block_number: int) -> None:
        self.last_indexed = block_number
        self.set_calls.append(block_number)

    async def get_block_coverage(self):
        return self.coverage

    async def save_block_coverage(self, state) -> None:
        self.coverage = state

    @asynccontextmanager
    async def session(self):
        yield FakeSession()


class FakeClient:
    def __init__(self) -> None:
        self.failed_hashes = {"block-10-b"}
        self.blocks = [
            {"blockNumber": 10, "blockHash": "block-10-a"},
            {"blockNumber": 10, "blockHash": "block-10-b"},
            {"blockNumber": 11, "blockHash": "block-11-a"},
            {"blockNumber": 12, "blockHash": "block-12-a"},
        ]

    async def get_last_finalized_block(self) -> dict[str, int]:
        return {"blockNumber": 12}

    async def get_blocks_by_height(
        self, start: int, end: int
    ) -> BlocksByHeightPage:
        assert (start, end) == (10, 12)
        return BlocksByHeightPage(blocks=self.blocks, pruned=[], unavailable=[])

    async def get_block_details(self, block_hash: str):
        if block_hash in self.failed_hashes:
            return None
        summary = next(
            block for block in self.blocks if block["blockHash"] == block_hash
        )
        return {
            "blockInfo": {
                "blockNumber": summary["blockNumber"],
                "blockHash": block_hash,
            },
            "deploys": [],
        }


@pytest.mark.asyncio
async def test_sync_retries_a_failed_sibling_before_advancing(
    monkeypatch,
) -> None:
    fake_database = FakeDatabase()
    fake_client = FakeClient()
    indexer = BlockIndexer()
    indexer.client = fake_client
    indexer._process_block = AsyncMock()

    monkeypatch.setattr("src.block_indexer.db", fake_database)
    monkeypatch.setattr("src.block_indexer.settings.batch_size", 3)
    monkeypatch.setattr("src.block_indexer.settings.start_from_block", 0)
    monkeypatch.setattr("src.block_indexer.settings.delay_before_node", 0)

    await indexer._sync_blocks()

    assert fake_database.last_indexed == 9
    assert fake_database.set_calls == []

    fake_client.failed_hashes.clear()
    await indexer._sync_blocks()

    assert fake_database.last_indexed == 12
    assert fake_database.set_calls == [12]
    assert indexer._process_block.await_count == 5


@pytest.mark.asyncio
@pytest.mark.parametrize("legacy", [False, True])
@pytest.mark.parametrize("replay_available", [False, True])
async def test_ambiguous_summary_allows_sync_only_after_block_processing(
    monkeypatch, legacy, replay_available
):
    database = FakeDatabase()
    database.last_indexed = 11
    monkeypatch.setattr("src.block_indexer.db", database)
    monkeypatch.setattr("src.block_indexer.settings.start_from_block", 0)
    monkeypatch.setattr("src.block_indexer.settings.delay_before_node", 0)
    async with node_api(-1, legacy=legacy, amount_raw="") as node:
        node.client.get_blocks_by_height = AsyncMock(
            return_value=BlocksByHeightPage(
                blocks=[{"blockNumber": 12, "blockHash": BLOCK_HASH}],
                pruned=[],
                unavailable=[],
            )
        )
        indexer = BlockIndexer()
        indexer.client = node.client
        indexer._process_block = AsyncMock(
            side_effect=(
                None if replay_available else ReportUnavailable("Replay unavailable")
            )
        )

        await indexer._sync_blocks()
        await indexer._sync_blocks()

        if replay_available:
            assert database.last_indexed == 12
            assert database.set_calls == [12]
            assert indexer._process_block.await_count == 1
        else:
            assert database.last_indexed == 11
            assert database.set_calls == []
            assert indexer._process_block.await_count == 2
        processed_block = indexer._process_block.call_args.args[0]
        transfer = processed_block["deploys"][0]["transfers"][0]
        assert transfer["amountRaw"] is None


@pytest.mark.asyncio
@pytest.mark.parametrize("anchor", [20, 200])
async def test_fresh_cursor_cannot_skip_a_restored_observers_missing_prefix(monkeypatch, anchor):
    from src.block_indexer import ObserverStartUnavailable

    database = FakeDatabase()
    database.last_indexed = -1
    monkeypatch.setattr("src.block_indexer.db", database)
    monkeypatch.setattr("src.block_indexer.settings.start_from_block", 0)
    monkeypatch.setattr("src.block_indexer.settings.batch_size", 50)
    indexer = BlockIndexer()
    indexer.client = AsyncMock()
    indexer.client.get_last_finalized_block.return_value = {"blockNumber": 250}

    def page(first, last):
        blocks = [{"blockNumber": i} for i in range(max(first, anchor), last + 1)]
        return BlocksByHeightPage(blocks=blocks, pruned=[], unavailable=[])

    indexer.client.get_blocks_by_height.side_effect = page
    with pytest.raises(ObserverStartUnavailable, match=f"set START_FROM_BLOCK={anchor}"):
        await indexer._sync_blocks()
    assert database.set_calls == []


def test_retention_alert_uses_cursor_headroom_independently_of_lag(monkeypatch):
    from unittest.mock import Mock
    from prometheus_client import REGISTRY
    from src.alerts import AlertKind

    alerts = Mock()
    indexer = BlockIndexer(alerts=alerts)
    monkeypatch.setattr("src.block_indexer.settings.retention_alert_blocks", 50)
    indexer._track_retention(200, 250)
    alerts.notify.assert_not_called()
    indexer._track_retention(200, 249)
    assert alerts.notify.call_args.args[0].kind is AlertKind.RETENTION_MARGIN_LOW
    assert REGISTRY.get_sample_value("indexer_retention_margin_blocks") == 49
    indexer._track_retention(250, 249)
    assert REGISTRY.get_sample_value("indexer_retention_margin_blocks") == -1
