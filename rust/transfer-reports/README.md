# Native replay report parser experiment

The PyO3 module implements the ten parser functions exported by the Python reference and the transfer tracker's `observe` method. For the node's UTF-8 envelope, `trace_events` borrows each deploy's JSON from the request buffer, decodes one deploy at a time with serde_json, and creates the Python objects returned to the worker's caller. Python represents signed arbitrary-precision amounts. Both implementations use the Indexer's exact amount validator. Python owns the tracker's public state and exception classes.

The original object-based path handles inputs outside the native decoder's supported shapes, including unknown envelope fields and channels requiring Python-specific JSON number or Unicode formatting. The differential tests cover that fallback and check that a standard node report can be parsed with Python's JSON encoder and decoder disabled.

The service loads the extension when `asi_transfer_reports` is on its Python path. The default container uses the Python implementation. The experiment runs on recorded inputs and local fixtures.

## Build and verify

Run from the Indexer repository root in Linux or WSL with stable Rust, Python 3.12 or newer, and rust-anything 5.3.0. Use a release build for timings.

```bash
crate=rust/transfer-reports
rust-anything build "$crate"
export PYTHONPATH="$PWD/$crate/python:$PWD"
python3 -c 'from src import transfer_reports as p; import asi_transfer_reports as n; assert p.trace_events is n.trace_events'
```

With a local Linux Docker engine, build the project's test image. It supplies Python 3.15.2, locked dependencies and generated protocol bindings.

```bash
docker build --target test -t asi-indexer-rust-pilot .
native_mount="$PWD/$crate/python/asi_transfer_reports:/app/asi_transfer_reports:ro"
docker run --rm --network none -v "$native_mount" asi-indexer-rust-pilot \
  python scripts/bench_transfer_reports.py --record-inputs > /tmp/transfer-report-inputs.jsonl
rust-anything record "$crate" --messages --count 30 --inputs /tmp/transfer-report-inputs.jsonl
rust-anything gate "$crate" --held-out-seed 258876674 --held-out-cases 300
docker run --rm --network none -v "$native_mount" asi-indexer-rust-pilot \
  python -W error::DeprecationWarning -m pytest tests/ -m 'not integration' --strict-markers
docker run --rm --network none -v "$native_mount" asi-indexer-rust-pilot \
  python scripts/bench_transfer_reports.py
```

For PostgreSQL and Hasura coverage, use the project's database compatibility workflow with the same native package mounted in the test container. Verify the import explicitly when running native checks.

## Original PyO3 implementation, 2026-12-10

Python reference revision `5493393442c7485b5888b467d7c0a28ae518098c`. Both parsers ran on Python 3.15.2 in the same Linux test container. The script constructs each byte buffer once, compares results, warms up the worker, then alternates backend order over 12 timed batches. Times below are medians per call. Worker times include serialization, interprocess communication and return to the caller. Node reads and database writes are outside the timed interval.

| Fixture | Bytes | Python direct, ms | Rust direct, ms | Python worker, ms | Rust worker, ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 deploy, 1 user payment attempt | 3,796 | 0.3032 | 0.2498 | 1.1350 | 1.0877 |
| 16 deploys, 8 user attempts each | 195,981 | 13.3333 | 11.1987 | 17.1035 | 15.3360 |
| 1 deploy, 1 attempt, 100,000 padding objects | 1,192,698 | 38.3720 | 38.9488 | 50.9360 | 52.7062 |

The dense fixture used about 10.3% less wall time through the worker. The padding-heavy fixture used about 3.5% more. These are synthetic inputs built from the project's fixtures. The script prints input SHA-256 digests so different runs can confirm identical bytes.

The rust-anything gate matched all 243 recorded cases and 862 additional inputs at seed 258876674. The full uint256 suite with disposable PostgreSQL and Hasura passed 572 tests and skipped 41 classic-profile checks. The classic unit suite passed 410 tests and skipped 25, with 178 integration cases deselected. The 24 existing transfer-report tests also passed with the Python fallback.

## Large transfer batches

The first measurements below used the object-based parser at `ce8dbaa`. The native wire decoder results follow the reproduction command.

Each fixture is one synthetic block with successful user payments, distinct return channels, amounts near the uint256 maximum, and the fixture's precharge and refund events. Each backend received identical bytes. Each sample used a fresh worker warmed with an empty report. The caller checked the deploy order, each successful amount in sequence and the digest of the complete ordered output after timing. All 32 samples passed these checks.

These are medians of four runs per backend, with alternating order, on Python 3.15.2 in a Linux container limited to two CPUs and 5 GiB. Round-trip time covers a call to the Indexer worker and return of the parsed events. CPU time covers parsing inside the worker. RSS is its Linux high-water mark immediately after parsing, before sending the result back.

| Deploys × user payments | Input bytes | Round trip Python / Rust (s) | Parser CPU Python / Rust (s) | Worker RSS Python / Rust (MiB) |
| --- | ---: | ---: | ---: | ---: |
| 500 × 10 | 7,484,807 | 0.889 / 0.850 | 0.791 / 0.727 | 115.3 / 119.3 |
| 1,000 × 10 | 14,969,833 | 1.852 / 1.776 | 1.649 / 1.506 | 203.5 / 210.7 |
| 500 × 50 | 32,426,475 | 4.111 / 3.848 | 3.645 / 3.273 | 406.4 / 422.2 |
| 1,000 × 50 | 64,843,315 | 8.230 / 8.277 | 7.203 / 6.820 | 733.1 / 754.7 |

For 50,000 payments the round-trip ranges overlapped (Python 8.17–9.16 s, Rust 7.70–8.28 s). This benchmark isolates the replay parser and its worker boundary. Network requests, database writes and cursor advancement require a separate sync benchmark.

Run from the Indexer repository root after building the extension and test image above. Mounting the script also supports the original pilot image.

```bash
docker run --rm --network none --cpus 2 --memory 5g --memory-swap 5g \
  -v "$native_mount" \
  -v "$PWD/scripts/bench_large_transfer_reports.py:/app/scripts/bench_large_transfer_reports.py:ro" \
  asi-indexer-rust-pilot python scripts/bench_large_transfer_reports.py
```

### Native wire decoder

Before changing the parser, three runs on the 64,843,315-byte fixture split the object-based path into stages. Median Python JSON decoding took 2.55 s, native traversal of the Python objects took 3.87 s, and releasing the decoded input tree took 0.16 s. A separate serialization check on the resulting 33,008,187-byte pickle took 0.50 s to write and 0.63 s to read (protocol 5, in memory).

The same benchmark, fixtures, output checks, container and limits produced the following medians after the change. The Python column comes from the same run as the new Rust column. CPU and RSS cover the parser process. The worker round trip includes sending the input and returning the events.

| Deploys × user payments | Round trip Python / Rust (s) | Parser CPU Python / Rust (s) | Worker RSS Python / Rust (MiB) |
| --- | ---: | ---: | ---: |
| 500 × 10 | 0.889 / 0.326 | 0.788 / 0.228 | 115.4 / 56.1 |
| 1,000 × 10 | 1.848 / 0.693 | 1.638 / 0.481 | 203.6 / 83.8 |
| 500 × 50 | 4.097 / 1.518 | 3.639 / 1.028 | 406.4 / 148.2 |
| 1,000 × 50 | 8.826 / 3.417 | 7.626 / 2.350 | 733.4 / 267.8 |

All 32 samples matched the recorded output digests and expected successful amounts. The largest fixture produced SHA-256 `15e6ddc955ae22ba95000621346f47e868b4ee1d0ce931bfb0c0eeec1500ef79` for the ordered output. The round trip on that fixture was 2.58 times faster; parser CPU time fell by 69.2% and worker RSS by 63.5%. End-to-end chain synchronization requires separate measurements of node reads and database writes.

The full uint256 suite with disposable PostgreSQL and Hasura passed 578 tests and skipped 41 classic-profile checks. The classic unit suite passed 416 tests and skipped 25, with 178 integration cases deselected. The rust-anything gate matched all 243 recorded and 862 additional inputs.
