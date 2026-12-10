"""Compare both parsers on identical fixture bytes inside the Indexer test environment."""

import asyncio
import gc
import hashlib
import json
from pathlib import Path
import statistics
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(ROOT), str(ROOT / "tests")]

import asi_transfer_reports as rust
from src import _transfer_reports_python as python
from src.off_loop import WorkerPool
from test_transfer_reports import expr, name, payment, report


def payload(deploy_count, payments, padding):
    deploys = []
    ids = []
    for index in range(deploy_count):
        events = []
        for n in range(payments):
            events.extend(payment((1 << 256) - 1 - n, success=n % 3 != 1))
        deploy = report(events)
        deploy["deployInfo"]["sig"] = f"deploy-{index}"
        deploys.append(deploy)
        ids.append(deploy["deployInfo"]["sig"])
    trace = {"blockInfo": {"blockHash": "block"}, "deploys": deploys}
    if padding:
        trace["padding"] = [{"n": i} for i in range(padding)]
    envelope = {"type": "block-traces-report", "report": trace}
    return json.dumps(envelope, separators=(",", ":")).encode(), "block", ids


async def elapsed_ms(fn, args, iterations, pool):
    gc.collect()
    start = time.perf_counter_ns()
    for _ in range(iterations):
        if pool is None:
            fn(*args)
        else:
            await pool.run(fn, *args)
    return (time.perf_counter_ns() - start) / iterations / 1e6


def recording_inputs():
    """Emit additional rust-anything inputs that exercise the Indexer's wire format."""
    for raw in (-1, 0, 1, (1 << 256) - 1, 1 << 256):
        events = payment(raw, success=False) + payment(raw)
        deploy = report(events)
        block = {"blockInfo": {"blockHash": "block"}, "deploys": [deploy]}
        body = json.dumps({"type": "block-traces-report", "report": block}).encode()
        for fn, args in (
            ("private_name", [name("aa" * 32)]),
            ("signed_integer", [expr("GBigInt", [255])]),
            ("deploy_events", [deploy]),
            ("transfer_results", [deploy]),
            ("block_events", [block, "block", ["test"]]),
            ("block_transfers", [block, "block", ["test"]]),
            ("trace_events", [{"$bytes": list(body)}, "block", ["test"]]),
        ):
            print(json.dumps({"fn": fn, "args": args}))


async def main():
    if sys.argv[1:] == ["--record-inputs"]:
        recording_inputs()
        return
    print(sys.version)
    print("mode case bytes sha256 python_ms rust_ms speedup")
    worker = WorkerPool(1)
    for case, deploys, payments, padding, iterations in (
        ("small", 1, 1, 0, 100),
        ("dense", 16, 8, 0, 5),
        ("large-padding", 1, 1, 100_000, 2),
    ):
        args = payload(deploys, payments, padding)
        expected = python.trace_events(*args)
        assert rust.trace_events(*args) == expected
        for backend in (python, rust):
            assert await worker.run(backend.trace_events, *args) == expected
        for mode, pool in (("direct", None), ("worker", worker)):
            samples = {python: [], rust: []}
            for run in range(12):
                order = (python, rust) if run % 2 == 0 else (rust, python)
                for backend in order:
                    samples[backend].append(
                        await elapsed_ms(backend.trace_events, args, iterations, pool)
                    )
            baseline, native = (statistics.median(samples[b]) for b in (python, rust))
            print(
                mode,
                case,
                len(args[0]),
                hashlib.sha256(args[0]).hexdigest(),
                f"{baseline:.4f}",
                f"{native:.4f}",
                f"{baseline / native:.3f}",
                flush=True,
            )


if __name__ == "__main__":
    asyncio.run(main())
