# Catch-up performance

The standalone Indexer was compared with the Python Indexer on identical
deterministic backlogs, identical gRPC blocks and HTTP replay reports, and fresh
PostgreSQL 18.6 databases. Both services committed the same ledger rows and the
same final cursor.

## Whole-service results

Medians of three paired runs. Each service and each PostgreSQL container had a
two-CPU quota. The timer started when the observer released the backlog and ended
when the final cursor became visible in PostgreSQL.

| Workload | Service | Catch-up | Deploys/s | Transfers/s | Indexer CPU | Peak memory (PSS) | PostgreSQL CPU |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 500 deploys × 10 transfers | Python | 27.44 s | 18.2 | 182 | 22.60 s | 292.6 MiB | 7.87 s |
| 500 deploys × 10 transfers | Rust | **3.64 s** | **137.5** | **1,375** | **0.60 s** | **22.1 MiB** | **2.83 s** |
| 1,000 deploys × 50 transfers | Python | 217.09 s | 4.6 | 230 | 167.23 s | 381.9 MiB | 64.64 s |
| 1,000 deploys × 50 transfers | Rust | **28.69 s** | **34.9** | **1,743** | **4.68 s** | **49.8 MiB** | **24.02 s** |

On the 50,000-transfer workload the Rust writer caught up **7.6× faster**, used
**87% less peak process-tree memory** and **97% less process CPU time**.

A separate run with migration 009 installed in both databases finished in
**26.85 s for Rust** and **211.02 s for Python**. After ingestion both databases
returned identical peak windows: 50 deployments in one second and 1,000 in 60
seconds (16.67 TPS). That run is not part of the three-pair medians.

## Method

- Python 3.15.2 production image from `5493393` and Rust 1.97.0 release image
  from `b0bb0dc`, both on the `uint256` profile with 18 decimals.
- WSL2 and Docker Desktop on Linux containers, Docker Engine 28.5.1, Compose
  2.40.3, eight logical CPUs and about 7.7 GiB of RAM available.
- A deterministic local gRPC/HTTP observer, two fresh databases and genesis
  already indexed. The services ran sequentially and alternated order between
  pairs. Database initialization, fixture generation and post-run comparisons
  were outside the timer.
- The sampler polled Linux procfs at 200 ms intervals. Peak PSS apportions
  shared pages. PostgreSQL CPU is the change in its own cgroup counter.
- Each pair checked both final cursors, counts and SHA-256 digests of stable
  projections across 15 tables and views. Eight contained ledger or balance data
  in this fixture; the other seven were empty in both databases.

Fixture digests:

| Workload | Fixture SHA-256 |
| --- | --- |
| 500 × 10 | `6369162e7bf61e60a25c226fb64d6aa66f890234d3510e52ad44bd0ab42f8139` |
| 1,000 × 50 | `56a891aa7cd8e3753ecf97913f64f034d5d2f943cbe6371b2957cabed497343b` |

## Merge aliases batch profile

`merge_aliases` runs for every DAG merge and is separate from catch-up. This
profile isolates it on a disposable PostgreSQL 18.6 database with the project
schema. The fixture has 97,000 linear blocks, 1,500 deploys with 50 calls each,
75,001 `native_transfer_calls`, 75,000 results, and one deploy with two
`event_index=0` calls. The repeated deploy's call and result blocks are the merge
block's parents. The full `INSERT` runs inside a transaction that is rolled back;
the alias table is empty at the start of each sample.

Medians of five warm runs with PostgreSQL's default JIT settings:

| Version | Full INSERT median | Plan cost | JIT |
| --- | ---: | ---: | --- |
| Recursive `heads` (before the grouped change) | 15.1 ms | 61,679 | no |
| Grouped `repeated` (PR #1) | 55.9 ms | 376,872 | compiled, 5/5 runs |
| Grouped `repeated` with JIT disabled for the statement | **4.6 ms** | 376,872 | no |

The planner estimated 308 repeated deploys when one was present. That estimate
pushed the grouped plan over the JIT threshold; compilation dominated the merge.
The fix keeps JIT enabled for the transaction and disables it only around this
statement. The batch profile is not part of CI; use a disposable database and
roll back the inserts.

## Interpretation

These numbers measure a fixed backlog of successful native transfers read from a
local synthetic observer. Live replay latency, report mix, storage, network
distance and concurrent reads change catch-up time and resource use. Successful
transfers and deployments are separate counts: one deployment can carry several
transfers.

The legacy Python service and its benchmark harness remain available for
historical comparison. See
[the benchmark harness](https://github.com/asi-alliance/asi-chain-indexer-python/tree/38e6c716dbe240061a214a4497c4bb9ca9f306a2/tests/rust_runtime)
and [the original report](https://github.com/asi-alliance/asi-chain-indexer-python/blob/7a5c80bbb7b40a27bfdbe8defa998f52dbb2d466/docs/benchmarks/standalone-rust.md).

## Replay decoding under pool pressure

The [storage benchmark](../crates/indexer/src/storage/tests/replay.rs) measures
how long concurrent block reads wait while the writer processes a large
replay. Run it in a separate process with a local PostgreSQL role that can
create disposable databases.

```sh
INDEXER_STORAGE_TEST_ADMIN_URL=postgres://postgres@127.0.0.1:5432/postgres \
  cargo test --locked --release --workspace -- --ignored --nocapture \
  --exact storage::tests::replay::replay_under_pool_pressure
```

Each run builds a 5,084,279-byte report with 256 deployments, 49,152 ordinary
events and one successful native transfer. The test occupies all three pool
connections, starts the writer and launches 20 concurrent requests to
`GET /api/blocks?limit=1` after a 1 ms delay. It releases one connection
10 ms after launching the requests. Both versions use the same fixture,
connection timing and HTTP handler. The report is already in memory when the
writer starts, so the timings exclude observer latency.

Medians of five paired release runs with alternating order on Linux x86-64,
Rust 1.97.0, four Tokio workers and PostgreSQL 18.6 over a local Unix socket
with JIT disabled. The control build moves the deployment checks and replay
decode back inside the transaction, after the parent check as in `bbc8f03`.
The parser and stage timers are identical. Peak RSS is the test process
high-water mark on Linux, including the fixture and HTTP server.

| Measurement | Decode inside transaction | Decode before pool acquisition |
| --- | ---: | ---: |
| API latency p95 per burst | 233.6 ms | 23.4 ms |
| Writer pool wait | 14.06 ms | 0.22 ms |
| Transaction duration | 211.9 ms | 45.0 ms |
| Decode duration | 161.7 ms | 142.7 ms |
| Peak RSS | 16.14 MiB | 16.24 MiB |

Moving the parse before acquisition let the API use the available connection
during decoding. Decode time varied between runs and peak RSS was similar.
The burst deliberately creates contention and does not predict production
throughput. The benchmark checks the stored outcome without imposing
machine-specific latency thresholds.
