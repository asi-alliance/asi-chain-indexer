# Catch-up performance

## Durable transfer replay

The optional queue makes blocks visible while the observer is still serving
execution reports. On a burst, one worker with the same observer concurrency
as the serial control finished transfer history **later** than the control.
The queue drained 8.60 s after the block cursor caught up. Four workers cut
that gap to 0.95 s using four concurrent requests. The extra transactions
increased SQL work and the four-worker run increased read latency.

### Workload

One release run per cell on the same x86-64 Linux host with Rust 1.97.0.
The test process had a four-CPU quota and 2 GiB limit. PostgreSQL 18.6 had
a separate four-CPU quota, 4 GiB limit, temporary storage, JIT off and
`pg_stat_statements` enabled. Each run started with an empty database plus
genesis. The writer, workers, loopback HTTP observer and readers shared one
process, so peak RSS covers all of them together. There were no child workers.

Each of 32 groups offered 16 sibling blocks, one later completion and one
empty merge over three heights. The same 576 blocks carried 544 deploys,
288 successful transfers and 4,503,640 replay bytes. The mock delayed each
report by 8 ms. Two readers repeatedly fetched `GET /api/blocks?limit=5`,
waiting 20 ms after each response. A sampler polled coverage every 50 ms.

Block bodies were already in memory. The serial control fetched one replay
then called the synchronous writer. This isolates the storage and replay
stages and excludes normal block prefetch, discovery and gRPC body latency.
The one-worker run kept the same single-request limit. The four-worker run
measured the effect of increasing observer concurrency. The queued modes
shared a 16 MiB response budget. A separate timed decode pass on the same
payloads after the control burst averaged 31.9 µs per block, with a
52.7 µs p95 among blocks with reports.

### Throughput and lag

The interval is milliseconds between groups. Block and deploy rates use
time to the last block cursor. Transfer rates include draining the queue.
SQL counts include readers, sampling and workers. The last column gives
seconds to the block cursor and to observed transfer completion.

| Interval | Workers | Blocks/min | Deploys/s | Transfers/s | SQL/block | RSS MiB | API p95 ms | Peak requests | Peak jobs | Block / transfer s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Burst | Sync | 4223 | 66.5 | 35.1 | 13.8 | 26.55 | 0.92 | 1 | 0 | 8.18 / 8.21 |
| Burst | 1 | 30467 | 479.6 | 29.6 | 30.7 | 26.51 | 0.95 | 1 | 503 | 1.13 / 9.74 |
| Burst | 4 | 28157 | 443.2 | 132.3 | 29.3 | 26.65 | 3.68 | 4 | 254 | 1.23 / 2.18 |
| 500 | Sync | 2196 | 34.6 | 18.3 | 15.3 | 26.32 | 1.00 | 1 | 0 | 15.74 / 15.76 |
| 500 | 1 | 2221 | 35.0 | 18.2 | 32.0 | 26.76 | 0.97 | 1 | 16 | 15.56 / 15.83 |
| 500 | 4 | 2219 | 34.9 | 18.4 | 32.2 | 26.53 | 2.94 | 4 | 11 | 15.57 / 15.64 |
| 200 | Sync | 4299 | 67.7 | 35.8 | 13.8 | 26.43 | 0.93 | 1 | 0 | 8.04 / 8.05 |
| 200 | 1 | 5532 | 87.1 | 28.7 | 30.8 | 26.42 | 0.96 | 1 | 221 | 6.25 / 10.04 |
| 200 | 4 | 5527 | 87.0 | 45.5 | 30.3 | 26.70 | 4.26 | 4 | 10 | 6.25 / 6.33 |

Each burst sample shows heights behind the offered tip as block lag / transfer
lag. Values use the nearest sample and stay at zero after completion.

| Workers | 0 s | 1 s | 2 s | 4 s | 6 s | 8 s | 10 s | 12 s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Sync | 96/96 | 87/87 | 75/75 | 51/51 | 27/27 | 3/3 | 0/0 | 0/0 |
| 1 | 96/96 | 12/87 | 0/77 | 0/57 | 0/39 | 0/18 | 0/0 | 0/0 |
| 4 | 96/96 | 21/54 | 0/8 | 0/0 | 0/0 | 0/0 | 0/0 | 0/0 |

For paced arrivals each cell reports the maximum block lag / transfer lag /
pending jobs during eight consecutive groups. Peaks can occur at different
times. All nine runs ended with zero lag and no outstanding jobs.

| Interval | Workers | Groups 1–8 | 9–16 | 17–24 | 25–32 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 500 | Sync | 3/3/0 | 3/3/0 | 3/3/0 | 3/3/0 |
| 500 | 1 | 3/3/16 | 3/3/16 | 3/3/16 | 3/3/15 |
| 500 | 4 | 3/3/8 | 3/3/8 | 3/3/9 | 3/3/11 |
| 200 | Sync | 9/9/0 | 15/15/0 | 18/18/0 | 24/24/0 |
| 200 | 1 | 3/12/67 | 3/21/122 | 3/30/176 | 3/39/221 |
| 200 | 4 | 3/3/10 | 3/3/9 | 3/3/10 | 3/3/10 |

At 500 ms per group (36 blocks, 34 deploys and 18 transfers per second),
all modes stayed within one group. At 200 ms (90 blocks, 85 deploys and
45 transfers per second), the single worker accumulated a backlog while the
block writer kept up. Only four workers kept both stages within one group.
These short synthetic runs establish observed rates for this workload.
Monitor both lag and job age before increasing traffic.

### Reproduction

Use a disposable local PostgreSQL role with database creation privileges
and `pg_stat_statements` preloaded. Set `INDEXER_STORAGE_TEST_ADMIN_URL`
to its admin database. Run each combination in its own process.

```sh
for period in 0 500 200; do
  for workers in 0 1 4; do
    INDEXER_REPLAY_BENCH=1 INDEXER_REPLAY_PERIOD_MS="$period" \
      TRANSFER_REPLAY_WORKERS="$workers" TRANSFER_REPLAY_BUDGET_BYTES=16777216 \
      cargo test --locked --release --workspace -- --ignored --nocapture \
        --exact storage::tests::queue::benchmark::mixed_replay_load
  done
done
```

Workers use parent completion as their eligibility condition. Waiting for
per-hash finality could defer a report beyond observer retention. Enabling
that policy would require refreshing eligibility for each hash, measuring
report availability through finalization and proving that a descendant can
still recover a delayed invocation. This experiment provides no such retention
guarantee, so the queue does not add a finality gate.

### Blocked replay jobs

The [ready replay index](../migrations/README.md#ready-replay-index) stores the
number of outstanding direct parents per job. Only pending jobs at zero enter
the due index. Status still scans the queue once for exact counts, the oldest
job and the earliest incomplete height. The same statement uses a second
index to sample up to ten jobs, listing stopped jobs first.

The [benchmark](../crates/indexer/src/storage/tests/queue/backlog.rs) uses
disposable PostgreSQL 18.6 databases with `pg_stat_statements` preloaded.
Set `INDEXER_STORAGE_TEST_ADMIN_URL` to a loopback role able to create
databases and the extension. For the control, copy only the benchmark module
into `d395e7b` and add `mod backlog;` to `storage/tests/queue.rs`.

```sh
INDEXER_BACKLOG_BENCH=1 cargo test --release --locked replay_backlog_benchmark -- --ignored --nocapture
```

The test seeds a chain of empty jobs with an exhausted root at schema
`20261230160800`, applies pending migrations and analyzes the queue. It calls
the actual scheduler query with four slots and no running jobs, checks status,
then queues an independent sibling due after the blocked chain. Each number is
the median of three runs, each using five warm calls including the database
round trip. Values show the control followed by revision `20270101210036`.

| Jobs | Empty poll ms | Late sibling ms | Replay status ms |
| ---: | ---: | ---: | ---: |
| 1,000 | 1.105 → 0.335 | 1.166 → 0.340 | 1.780 → 0.886 |
| 20,000 | 14.880 → 0.458 | 10.787 → 0.491 | 47.017 → 4.617 |
| 100,000 | 55.605 → 0.775 | 61.979 → 0.581 | 412.002 → 18.902 |

At 100,000 jobs, the five status calls together read 3,605 temporary blocks
and wrote 3,605 on the control. No other run used temporary blocks.

A separate run queues 1,024 empty blocks on four independent chains through
`Store::index_block`, stops and requeues the four roots, then starts the real
workers with an eight-connection pool. A loopback reader calls `GET /status`
with a 10 ms pause until coverage reaches height 256. Throughput includes that
last poll and child locking during the parent recheck. The last two columns
measure mean SQL execution time for the job insert and delete alone, including
triggers. Each cell reports the median of three runs.

| Workers | Jobs/s | Status p95 ms | Insert ms | Delete ms |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 291.8 → 404.9 | 5.876 → 3.426 | 0.0701 → 0.3273 | 0.0328 → 0.2981 |
| 4 | 2,303.0 → 2,102.1 | 10.915 → 15.756 | 0.0941 → 0.3156 | 0.0169 → 0.1879 |

The index shifts work to enqueue and completion. With four workers, throughput
fell and status p95 rose in short runs with only 25–34 requests. Empty jobs exercise
database scheduling and ledger commits without observer or decoding costs.
These synthetic rates do not predict live throughput.

## Whole-service comparison with the Python Indexer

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
