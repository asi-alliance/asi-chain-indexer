"""Refresh stored block finality using the observer's verdict for each hash."""

import asyncio
import inspect
import json
from dataclasses import dataclass
from typing import Optional

import structlog
from prometheus_client import Counter

from src.config import settings
from src.time_utils import utc_now

logger = structlog.get_logger(__name__)
SCAN_HEIGHTS = 512  # bound each database read using the existing block_number index
BATCH_SIZE = 16
STATUS_KEY = "block_finality_status"
HISTORY_STATUS_KEY = "block_finality_history_status"

finality_verdicts = Counter(
    "indexer_block_finality_verdicts_total",
    "Observer block-finality verdicts by result",
    ["verdict"],
)
finality_promotions = Counter(
    "indexer_block_finality_promotions_total",
    "Stored blocks promoted from unfinalized to finalized",
)


@dataclass
class FinalityBatch:
    checked: int = 0
    confirmed: int = 0
    negative: int = 0
    unknown: int = 0
    updated: int = 0
    unavailable: int = 0


def sweep_bounds(
    tip: int, finalized_height: Optional[int], *, recent: bool
) -> Optional[tuple[int, int]]:
    """Split the indexed prefix at the recent window, including rows below the LFB."""
    if finalized_height is not None:
        tip = min(tip, finalized_height)
    if tip < 0:
        return None
    split = max(0, tip - settings.finality_recent_heights + 1)
    first, last = (split, tip) if recent else (0, split - 1)
    return (first, last) if first <= last else None


async def _check_rows(database, client, rows, *, dry_run: bool) -> FinalityBatch:
    stats = FinalityBatch(checked=len(rows))
    confirmed = []
    for row in rows:
        block_hash = row["block_hash"]
        try:
            verdict = await client.is_block_finalized(block_hash)
            if verdict is None:
                stats.unknown += 1
                finality_verdicts.labels("unknown").inc()
            elif verdict:
                confirmed.append(block_hash)
                finality_verdicts.labels("finalized").inc()
            else:
                stats.negative += 1
                finality_verdicts.labels("not_finalized").inc()
        except Exception as exc:
            # One bad row must not stall the range. A retryable RPC error and an
            # unexpected per-hash failure both leave the row eligible later.
            if not stats.unavailable:
                logger.warning(
                    "Block finality read failed",
                    block_hash=block_hash,
                    error=str(exc),
                )
            stats.unavailable += 1
            finality_verdicts.labels("unavailable").inc()
    stats.confirmed = len(confirmed)
    if confirmed and not dry_run:
        changed = await database.execute_raw(
            """
            UPDATE blocks SET finalization_status = 'finalized'
            WHERE block_hash = ANY($1::varchar[]) AND finalization_status = 'unfinalized'
            RETURNING block_hash
            """,
            confirmed,
        )
        stats.updated = len(changed)
        if stats.updated:
            finality_promotions.inc(stats.updated)
    return stats


async def recheck_range(
    database,
    client,
    first,
    last,
    *,
    batch_size=BATCH_SIZE,
    dry_run=False,
    descending=False,
):
    """Visit each pending hash once in this inclusive range, including siblings.

    ``descending`` walks the range newest-first so a height that just left the
    recent window is rechecked before older history. The cursor is a
    ``(block_number, block_hash)`` tuple, so multiple blocks at one height are
    neither skipped nor visited twice.
    """
    if first > last:
        return
    if descending:
        high = last
        while high >= first:
            low = max(first, high - SCAN_HEIGHTS + 1)
            after_height, after_hash = high + 1, ""
            while True:
                rows = await database.execute_raw(
                    """
                    SELECT block_number, block_hash FROM blocks
                    WHERE finalization_status = 'unfinalized' AND block_number BETWEEN $1 AND $2
                      AND (block_number, block_hash) < ($3, $4)
                    ORDER BY block_number DESC, block_hash DESC LIMIT $5
                    """,
                    low,
                    high,
                    after_height,
                    after_hash,
                    batch_size,
                )
                yield await _check_rows(database, client, rows, dry_run=dry_run)
                if len(rows) < batch_size:
                    break
                after_height, after_hash = (
                    rows[-1]["block_number"],
                    rows[-1]["block_hash"],
                )
            high = low - 1
    else:
        low = first
        while low <= last:
            high = min(low + SCAN_HEIGHTS - 1, last)
            after_height, after_hash = low - 1, ""
            while True:
                rows = await database.execute_raw(
                    """
                    SELECT block_number, block_hash FROM blocks
                    WHERE finalization_status = 'unfinalized' AND block_number BETWEEN $1 AND $2
                      AND (block_number, block_hash) > ($3, $4)
                    ORDER BY block_number, block_hash LIMIT $5
                    """,
                    low,
                    high,
                    after_height,
                    after_hash,
                    batch_size,
                )
                yield await _check_rows(database, client, rows, dry_run=dry_run)
                if len(rows) < batch_size:
                    break
                after_height, after_hash = (
                    rows[-1]["block_number"],
                    rows[-1]["block_hash"],
                )
            low = high + 1


async def pending_count(database, first: int, last: int) -> int:
    """Count rows still awaiting a verdict in an inclusive height range."""
    if first > last:
        return 0
    rows = await database.execute_raw(
        """
        SELECT COUNT(*) AS count FROM blocks
        WHERE finalization_status = 'unfinalized' AND block_number BETWEEN $1 AND $2
        """,
        first,
        last,
    )
    return int(rows[0]["count"]) if rows else 0


async def _finalized_height(provider) -> Optional[int]:
    if provider is None:
        return None
    value = provider() if callable(provider) else provider
    if inspect.isawaitable(value):
        value = await value
    return value


async def _store_status(database, key: str, summary: dict) -> None:
    await database.execute_raw(
        """
        INSERT INTO indexer_state (key, value, updated_at)
        VALUES ($1, $2, NOW())
        ON CONFLICT (key) DO UPDATE
        SET value = EXCLUDED.value, updated_at = NOW()
        """,
        key,
        json.dumps(summary, sort_keys=True),
    )


async def _watch_range(database, client, *, recent: bool, finalized_height) -> None:
    key = STATUS_KEY if recent else HISTORY_STATUS_KEY
    next_high = None
    while True:
        summary = {
            "scope": "recent" if recent else "history",
            "checked": 0,
            "confirmed": 0,
            "negative": 0,
            "unknown": 0,
            "promoted": 0,
            "unavailable": 0,
            "remaining": 0,
            "finalized_height": None,
            "from_height": None,
            "to_height": None,
        }
        try:
            tip = await database.get_last_indexed_block()
            lfb = await _finalized_height(finalized_height)
            summary["finalized_height"] = lfb
            bounds = sweep_bounds(tip, lfb, recent=recent)
            if bounds is not None:
                first, last = bounds
                if not recent:
                    if next_high is None:
                        saved = await database.execute_raw(
                            "SELECT value::jsonb->>'next_height' AS height FROM indexer_state WHERE key=$1",
                            key,
                        )
                        if saved and saved[0]["height"] is not None:
                            next_high = int(saved[0]["height"])
                    if next_high is not None:
                        last = min(last, next_high)
                    first = max(first, last - SCAN_HEIGHTS + 1)
                    summary["next_height"] = first - 1 if first else None
                summary["from_height"], summary["to_height"] = first, last
                async for page in recheck_range(
                    database, client, first, last, descending=True
                ):
                    summary["checked"] += page.checked
                    summary["confirmed"] += page.confirmed
                    summary["negative"] += page.negative
                    summary["unknown"] += page.unknown
                    summary["promoted"] += page.updated
                    summary["unavailable"] += page.unavailable
                    await asyncio.sleep(max(1, settings.sync_interval))
                summary["remaining"] = await pending_count(database, first, last)
            summary["updated_at"] = utc_now().isoformat()
            await _store_status(database, key, summary)
            next_high = summary.get("next_height")
            logger.info("Block finality sweep", **summary)
        except Exception:
            logger.exception("Block finality sweep failed", recent=recent)
        await asyncio.sleep(max(1, settings.sync_interval))


async def watch_block_finality(database, client, finalized_height=None) -> None:
    """Run the recent and historical sweeps until cancelled.

    ``finalized_height`` is the observer's last finalized height, supplied by the
    sync loop and caps reads when the observer is behind the stored cursor.
    """
    async with asyncio.TaskGroup() as tasks:
        for recent in (True, False):
            tasks.create_task(
                _watch_range(
                    database,
                    client,
                    recent=recent,
                    finalized_height=finalized_height,
                )
            )
