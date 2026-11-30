"""Refresh stored block finality using the observer's verdict for each hash."""

import asyncio
from dataclasses import dataclass

import grpc
import structlog

from src.config import settings
from src.read_cache import read_cache

logger = structlog.get_logger(__name__)
RECENT_HEIGHTS = 64
SCAN_HEIGHTS = 512  # bound each database read using the existing block_number index
BATCH_SIZE = 16


@dataclass
class FinalityBatch:
    checked: int = 0
    confirmed: int = 0
    updated: int = 0
    unavailable: int = 0


async def recheck_range(database, client, first, last, *, batch_size=BATCH_SIZE, dry_run=False):
    """Visit each pending hash once in this inclusive range, including same-height siblings."""
    for low in range(first, last + 1, SCAN_HEIGHTS):
        high = min(low + SCAN_HEIGHTS - 1, last)
        after_height, after_hash = low - 1, ""
        while True:
            rows = await database.execute_raw(
                """
                SELECT block_number, block_hash FROM blocks
                WHERE finalization_status = 'unfinalized' AND block_number BETWEEN $1 AND $2
                  AND (block_number, block_hash) > ($3, $4)
                ORDER BY block_number, block_hash LIMIT $5
                """, low, high, after_height, after_hash, batch_size,
            )
            stats = FinalityBatch(checked=len(rows))
            confirmed = []
            for row in rows:
                block_hash = row["block_hash"]
                try:
                    if await client.is_block_finalized(block_hash) is True:
                        confirmed.append(block_hash)
                except (grpc.RpcError, TimeoutError) as exc:
                    if not stats.unavailable:
                        logger.warning("Block finality read failed", block_hash=block_hash, error=str(exc))
                    stats.unavailable += 1
            stats.confirmed = len(confirmed)
            if confirmed and not dry_run:
                changed = await database.execute_raw(
                    """
                    UPDATE blocks SET finalization_status = 'finalized'
                    WHERE block_hash = ANY($1::varchar[]) AND finalization_status = 'unfinalized'
                    RETURNING block_hash
                    """, confirmed,
                )
                stats.updated = len(changed)
                if changed:
                    read_cache.invalidate("block")
            yield stats
            if len(rows) < batch_size:
                break
            after_height, after_hash = rows[-1]["block_number"], rows[-1]["block_hash"]


async def _watch_range(database, client, *, recent):
    while True:
        try:
            tip = await database.get_last_indexed_block()
            split = max(0, tip - RECENT_HEIGHTS + 1)
            first, last = (split, tip) if recent else (0, split - 1)
            async for _ in recheck_range(database, client, first, last):
                await asyncio.sleep(max(1, settings.sync_interval))
        except Exception:
            logger.exception("Block finality sweep failed", recent=recent)
        await asyncio.sleep(max(1, settings.sync_interval))


async def watch_block_finality(database, client):
    # An old backlog or a consistently unavailable hash must not hold up head finality.
    async with asyncio.TaskGroup() as tasks:
        for recent in (True, False):
            tasks.create_task(_watch_range(database, client, recent=recent))
