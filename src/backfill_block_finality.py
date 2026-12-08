"""Recheck historical unfinalized blocks against the configured observer by hash."""

import argparse
import asyncio

from src.block_finality import BATCH_SIZE, FinalityBatch, recheck_range
from src.database import db
from src.grpc_node_client import GrpcNodeClient


async def backfill(args):
    await db.connect()
    client = GrpcNodeClient()
    try:
        rows = await db.execute_raw("SELECT max(block_number) AS height FROM blocks")
        last = rows[0]["height"]
        totals = FinalityBatch()
        if last is not None:
            if args.to_height is not None:
                last = min(last, args.to_height)
            async for page in recheck_range(
                db, client, args.from_height, last, batch_size=args.batch_size, dry_run=args.dry_run
            ):
                totals.checked += page.checked
                totals.updated += page.updated
                totals.confirmed += page.confirmed
                totals.negative += page.negative
                totals.unknown += page.unknown
                totals.unavailable += page.unavailable
        print(f"checked={totals.checked} confirmed={totals.confirmed} updated={totals.updated} "
              f"unfinalized={totals.negative} unavailable={totals.unavailable} unknown={totals.unknown}")
        return int(totals.unavailable > 0)
    finally:
        await client.close()
        await db.disconnect()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--from-height", type=int, default=0)
    parser.add_argument("--to-height", type=int)
    parser.add_argument("--batch-size", type=int, default=BATCH_SIZE)
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    if args.from_height < 0 or (args.to_height is not None and args.to_height < args.from_height):
        parser.error("expected 0 <= from-height <= to-height")
    if not 1 <= args.batch_size <= 256:
        parser.error("--batch-size must be between 1 and 256")
    return asyncio.run(backfill(args))


if __name__ == "__main__":
    raise SystemExit(main())
