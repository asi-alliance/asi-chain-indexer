"""Replay large, successful transfer batches through one warm Indexer worker."""

import asyncio
import gc
import hashlib
import importlib
import json
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from src.off_loop import WorkerPool

BACKENDS = ("src._transfer_reports_python", "asi_transfer_reports")
CASES = ((500, 10), (1000, 10), (500, 50), (1000, 50))
PREFIX = b'{"type":"block-traces-report","report":{"blockInfo":{"blockHash":"block"},"deploys":['
EMPTY = PREFIX + b"]}}"


def write_fixture(path, deploys, payments):
    sys.path.insert(0, str(ROOT / "tests"))
    from test_transfer_reports import payment, report

    # Generate one deploy at a time so fixture construction cannot dominate parser RSS.
    with path.open("wb") as stream:
        stream.write(PREFIX)
        for i in range(deploys):
            events = []
            for j in range(payments):
                transfer_id = i * payments + j + 1
                ret = hashlib.sha256(f"ret-{transfer_id}".encode()).hexdigest()
                events.extend(payment((1 << 256) - transfer_id, ret=ret))
            deploy = report(events)
            deploy["deployInfo"]["sig"] = f"deploy-{i}"
            if i:
                stream.write(b",")
            stream.write(json.dumps(deploy, separators=(",", ":")).encode())
        stream.write(b"]}}")


def measure_in_worker(backend, body, ids):
    parser = importlib.import_module(backend)
    gc.collect()
    cpu_start = time.process_time()
    wall_start = time.perf_counter()
    result = parser.trace_events(body, "block", ids)
    wall = time.perf_counter() - wall_start
    cpu = time.process_time() - cpu_start
    # Includes the process, input, decoded objects and returned event list.
    status = Path("/proc/self/status").read_text()
    peak_kib = next(
        int(s.split()[1]) for s in status.splitlines() if s.startswith("VmHWM:")
    )
    return result, wall, cpu, peak_kib / 1024


async def sample(backend, path, deploys, payments):
    ids = [f"deploy-{i}" for i in range(deploys)]
    body = path.read_bytes()
    pool = WorkerPool(1)
    await pool.run(measure_in_worker, backend, EMPTY, [])
    started = time.perf_counter()
    result, parse_s, cpu_s, rss_mib = await pool.run(
        measure_in_worker, backend, body, ids
    )
    roundtrip_s = time.perf_counter() - started

    # Check every expected successful movement and hash the complete ordered output.
    # Validation and hashing happen after timing, in the caller.
    tracker_type = importlib.import_module("src.transfer_reports").TransferTracker
    if backend == BACKENDS[0]:
        tracker_type = importlib.import_module(backend).TransferTracker
    digest = hashlib.sha256()
    for i, (expected_id, (actual_id, events)) in enumerate(
        zip(ids, result, strict=True)
    ):
        assert actual_id == expected_id
        tracker = tracker_type()
        successes = []
        for kind, data in events:
            if kind == "call":
                data = {**data, "id": data["event_index"]}
            matched = tracker.observe(kind, data)
            if matched and matched[1]:
                successes.append(matched[0]["amount"])
        assert successes == [
            (1 << 256) - (i * payments + j + 1) for j in range(payments)
        ]
        digest.update(
            json.dumps([actual_id, events], separators=(",", ":")).encode() + b"\n"
        )
    print(
        json.dumps(
            dict(
                parse_s=parse_s,
                cpu_s=cpu_s,
                worker_rss_mib=rss_mib,
                roundtrip_s=roundtrip_s,
                output_sha256=digest.hexdigest(),
            )
        ),
        flush=True,
    )


def main():
    if len(sys.argv) > 1:
        _, backend, filename, deploys, payments = sys.argv
        asyncio.run(sample(backend, Path(filename), int(deploys), int(payments)))
        return
    with tempfile.TemporaryDirectory() as directory:
        for deploys, payments in CASES:
            path = Path(directory) / "trace.json"
            write_fixture(path, deploys, payments)
            with path.open("rb") as stream:
                input_hash = hashlib.file_digest(stream, "sha256").hexdigest()
            print(
                f"deploys={deploys} payments={payments} bytes={path.stat().st_size} sha256={input_hash}",
                flush=True,
            )
            samples = {backend: [] for backend in BACKENDS}
            expected_hash = None
            for repeat in range(4):
                for backend in (BACKENDS if repeat % 2 == 0 else reversed(BACKENDS)):
                    cmd = [
                        sys.executable,
                        __file__,
                        backend,
                        str(path),
                        str(deploys),
                        str(payments),
                    ]
                    row = json.loads(subprocess.check_output(cmd))
                    output_hash = row.pop("output_sha256")
                    if expected_hash is None:
                        expected_hash = output_hash
                    assert output_hash == expected_hash
                    samples[backend].append(row)
                    print(f"  {repeat + 1} {backend} {row}", flush=True)
            for backend, rows in samples.items():
                medians = {
                    k: round(statistics.median(r[k] for r in rows), 4) for k in rows[0]
                }
                print(
                    f"median {deploys}x{payments} {backend} {medians} output={expected_hash}",
                    flush=True,
                )


if __name__ == "__main__":
    main()
