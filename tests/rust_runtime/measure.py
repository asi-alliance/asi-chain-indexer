"""Run in the workload PID namespace, from a separate container/cgroup."""
import asyncio
import json
import os
from pathlib import Path
import sys
import time

import aiohttp
import asyncpg


def resources():
    """Sum PSS once per process; CPU includes reaped workers via parent's times."""
    parents = {}
    stats = {}
    for stat in Path("/proc").glob("[0-9]*/stat"):
        try:
            fields = stat.read_text().rsplit(")", 1)[1].split()
            pid = int(stat.parent.name)
            parents[pid] = int(fields[1])
            stats[pid] = sum(map(int, fields[11:15]))
        except (FileNotFoundError, ProcessLookupError):
            continue
    def in_tree(pid):
        while pid > 1:
            pid = parents.get(pid, 0)
        return pid == 1
    cpu = pss = 0
    for pid in stats:
        if in_tree(pid):
            cpu += stats[pid]
            try:
                lines = Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()
            except (FileNotFoundError, ProcessLookupError):
                continue
            pss += next(int(line.split()[1]) for line in lines if line.startswith("Pss:"))
    return cpu/os.sysconf("SC_CLK_TCK"), pss/1024


async def run():
    target = sys.argv[1]
    db = await asyncpg.connect(f"postgresql://indexer:localonly@pg-{target}:5432/asichain")
    cursor_sql = "SELECT value::bigint FROM indexer_state WHERE key='last_indexed_block'"
    async with aiohttp.ClientSession() as session:
        async with session.get("http://observer:40453/ready") as response:
            response.raise_for_status()
            fixture = await response.json()
        tip = fixture["height"]
        assert await db.fetchval(cursor_sql) == 0, "benchmark requires an indexed genesis and fresh DB"
        cpu0, peak = resources()
        started = time.monotonic()
        async with session.post("http://observer:40453/control", json={"tip":tip}) as response:
            response.raise_for_status()
        while True:
            cpu, pss = resources()
            peak = max(peak, pss)
            if await db.fetchval(cursor_sql) == tip:
                break
            if time.monotonic()-started > 7200:
                raise TimeoutError("catch-up deadline exceeded")
            await asyncio.sleep(.2)
        elapsed = time.monotonic()-started
    n = await db.fetchval("SELECT count(*) FROM deployments")
    t = await db.fetchval("SELECT count(*) FROM transfers")
    print(json.dumps(dict(target=target, blocks=tip, deployments=n, transfers=t,
                          fixture_sha256=fixture["fixture_sha256"],
                          seconds=elapsed, process_cpu_seconds=cpu-cpu0,
                          sampled_peak_process_tree_pss_mib=peak,
                          deploys_per_second=n/elapsed, transfers_per_second=t/elapsed)))
    await db.close()


if __name__ == "__main__":
    asyncio.run(run())
