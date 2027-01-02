# Indexer performance

These benchmarks use synthetic data and disposable PostgreSQL databases.
The [replay workload](#durable-transfer-replay) measures client latency
while the writer is busy. The [transfer page timings](#transfer-pages)
measure SQL execution. For latency on your own workload, see the
[HTTP histogram](../README.md#metrics).

## Durable transfer replay

The [mixed replay benchmark](../crates/indexer/src/storage/tests/queue/benchmark.rs)
tracks two milestones from the same start time. The writer records the
last block cursor at height 96. A separate sampler checks transfer coverage
every 50 ms and records when it reaches the same height. A short gap between
the two readings can reflect polling delay even in synchronous mode.

### Workload

Each of 32 groups offered 16 sibling blocks, one later completion and one
empty merge over three heights. The same 576 blocks carried 544 deploys,
288 successful transfers and 4,503,640 replay bytes. The mock delayed each
report by 8 ms. Two readers repeatedly fetched `GET /api/blocks?limit=5`,
waiting 20 ms after each response. API p95 is the 95th percentile of
elapsed times from sending the request through reading the full response
body, pooling both readers' samples within one run.

Block bodies were already in memory. The serial control fetched one replay
then called the synchronous writer. This isolates the storage and replay
stages and excludes normal block prefetch, discovery and gRPC body latency.
The one-worker run kept the same single-request limit. The four-worker run
measured the effect of increasing observer concurrency. The queued modes
shared a 16 MiB response budget.

### Burst results

The [tested revision](https://github.com/asi-alliance/asi-chain-indexer/commit/0727609e474173639c4631e14ae2873d13885c4e)
used Rust 1.97.0 in release mode on x86-64 Linux. The writer, workers, mock
observer and readers shared four CPUs and 2 GiB. PostgreSQL 18.6 had four
CPUs, 4 GiB, temporary storage, JIT off and `pg_stat_statements` enabled.
Each run used a separate process and a fresh database. All runs used
`INDEXER_REPLAY_PERIOD_MS=0` to offer the entire workload in one burst.
`TRANSFER_REPLAY_WORKERS=0` selects synchronous replay. Values of 1 and 4
select queued replay with that many workers. The three rounds rotated
worker counts in the order 0/1/4, 1/4/0 and 4/0/1.

| Workers | HTTP reads per run | Block read p95 per run (ms) | Median block cursor (s) | Median transfer completion (s) | Median transfers/s |
| ---: | --- | --- | ---: | ---: | ---: |
| 0 | 769 / 742 / 743 | 0.940 / 0.820 / 0.817 | 7.98 | 8.00 | 36.0 |
| 1 | 963 / 983 / 926 | 0.981 / 0.995 / 0.937 | 1.15 | 10.41 | 27.7 |
| 4 | 255 / 250 / 253 | 5.916 / 5.630 / 6.205 | 1.24 | 2.78 | 103.8 |

The [README](../README.md#replay-benchmark) reports the median of the three
p95 values for each mode. The readers stop after transfer completion, so
faster runs yield fewer samples. This measures the local block list during
replay. It excludes network latency to a remote observer and the cost of
fetching block bodies.

### Throughput and lag

The [original results at `a802fc3`](https://github.com/asi-alliance/asi-chain-indexer/blob/a802fc34042b8c16dc61ba0ac97935efacf6ae53/docs/performance.md#durable-transfer-replay)
cover one release run per row on the same x86-64 Linux host with Rust 1.97.0.
The test process had a four-CPU quota and 2 GiB limit. PostgreSQL 18.6 had
a separate four-CPU quota, 4 GiB limit, temporary storage, JIT off and
`pg_stat_statements` enabled. Each run started with an empty database plus
genesis. Peak RSS covers the writer, workers, loopback HTTP observer and
readers together. [PR #22](https://github.com/asi-alliance/asi-chain-indexer/pull/22)
also reports a later run after changes to replay decoding.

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

In the burst with one worker, sampled queue depth peaked at 503 jobs.
Transfers finished later than with synchronous replay.
Four workers issued up to four concurrent
requests and finished transfers sooner, with more SQL calls per block
and higher read latency. A separate decode pass after the synchronous
burst averaged 31.9 µs per block, with a 52.7 µs p95 among blocks with reports.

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

Use Linux and a disposable local PostgreSQL instance with
`pg_stat_statements` preloaded. Set `INDEXER_STORAGE_TEST_ADMIN_URL`
to a local admin database with permission to create databases and the
extension. Run each combination in its own process. Set the period to
zero for the burst.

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

Workers wait for parent jobs to finish. The fixture keeps all reports
available. Check [replay coverage and recovery](configuration.md#durable-transfer-replay)
when using an observer that prunes history.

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

## Transfer pages

On a cache miss, [`GET /api/transfers`](../crates/indexer/src/api/reads.rs)
counts matching transfers and selects page keys in a single PostgreSQL
snapshot. The query sorts by deployment timestamp and transfer ID, both
descending, then fetches the full rows by ID.

[PR #53](https://github.com/asi-alliance/asi-chain-indexer/pull/53) measured
the query shipped in v0.3.1 at `9ac3a0e`. Each row shows **one SQL execution**
from `EXPLAIN (ANALYZE, BUFFERS)`. This test collected no HTTP latency
percentiles. PostgreSQL 18.6 used custom plans, `work_mem = 4MB`, JIT off
and `LIMIT 5`. Synthetic tables held 600,000 deployments (eight per timestamp)
and 400,000 transfers (two per matching deployment), with indexes on
timestamps, IDs and addresses.

| Page or filter | SQL execution | Temporary blocks read / written |
| --- | ---: | ---: |
| First page | 58.30 ms | 0 / 0 |
| Offset 300,000 | 728.89 ms | 19,595 / 19,602 |
| Sender only | 12.80 ms | 0 / 0 |
| Recipient only | 18.93 ms | 0 / 0 |
| Both filters, offset 5 | 2.15 ms | 0 / 0 |
| Sender with no matches | ≈2,100 ms | 0 / 0 |

The deep page still used temporary files. The query for a missing sender
took the longest despite returning no rows. Plans and execution time depend
on the distribution of addresses and on the cache state.

## Transfer bucket reconciliation

The [writer](../crates/indexer/src/storage/intents.rs) aggregates each batch
of timestamps into an integer multirange. On PostgreSQL 18.6 the aggregate ran
once as an InitPlan. A single scan of 8,640 buckets selected 1, 3 or 500 rows
for an index-only recount on `idx_transfers_timestamp_id`. The previous join
rejected 4,319,500 pairs on the clustered input and scanned the buckets again
to update the matches.

The fixture starts with a maximum block timestamp of 40,000,000 ms and
20,000 transfers at one-second intervals from 1,000 ms. Refresh 720 hours
with 300-second buckets. For each data condition run these cases in order on
the same database, retaining writes. Supply one timestamp at 1,000 ms,
the first 500 one-second points, then 500 sparse points at
`40000000 - i * 5100000` ms for `i` from 1 to 500. Use default JIT settings,
disable autovacuum on the two measured tables, and either analyze after
loading or additionally vacuum and analyze both before each case.

| Data | Input | Lock window, ms | Backfill, ms | Replay, transfers/s |
| --- | --- | ---: | ---: | ---: |
| Fresh | 1 | 128.67 → 5.85 | 160.49 → 9.73 | 6.1 → 66.4 |
| Fresh | 500 clustered | 1,707.82 → 6.84 | 1,791.12 → 87.39 | 1,877 → 3,536 |
| Fresh | 500 sparse | 1,350.53 → 10.86 | 1,504.09 → 172.53 | — |
| Vacuumed | 1 | 7.05 → 5.55 | 21.02 → 8.32 | 18.5 → 71.4 |
| Vacuumed | 500 clustered | 1,755.04 → 6.72 | 1,757.31 → 77.81 | 1,839 → 3,584 |
| Vacuumed | 500 sparse | 1,336.62 → 10.82 | 1,453.42 → 97.09 | — |

Arrows compare the previous join with the multirange query on disposable
databases. After one warm-up, measure the elapsed time from return of the
advisory lock statement through commit of the prepared update (median of
five), then run `EXPLAIN (ANALYZE, BUFFERS, TIMING OFF)`. Backfill measures
the complete `backfill_transfer_intents` call with one or 500 valid stored
terms (median of three). Replay measures `publish_replay` with predecoded
successful calls (median of five). All transfers in a replayed block share
one timestamp, so a sparse replay column would duplicate that case. These
single-worker measurements exclude network fetches and competing writers.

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

## Transfer alias checkpoints

The [merge query](../crates/indexer/src/storage/lifecycle.rs) uses
[incremental repeat tracking](../migrations/README.md#transfer-alias-indexes).
Each unresolved pair needs two ancestor hashes. A leaf cannot be an ancestor
yet, so its pair can wait. For remaining pairs, one recursive union walks the
parents for the whole batch. A previously checked merge can stop a path if it
has an exact answer for every target. New calls or delayed results can force a
fresh walk. There is no depth cutoff.

On disposable PostgreSQL 18.6, compare the grouped query at `d395e7b` with
the new query in the same database. Disable JIT, analyze the fixture, warm
each query once and time five transactions from begin to rollback. Report
median elapsed time. Take recursive rows and shared buffer hits from a
separate `EXPLAIN (ANALYZE, BUFFERS, TIMING OFF)`. Commit the new query once
per merge to advance the fixture. The timings exclude trace decoding, the
rest of the block transaction and commit durability.

| Fixture and merge height | Recursive rows, old → new | Shared hits, old → new | Transaction ms, old → new |
| --- | ---: | ---: | ---: |
| No duplicate, 20,000 | 0 → 0 | 206 → 0 | 7.13 → 3.04 |
| Side leaf, 1,000 | 1,000 → 0 | 6,577 → 19 | 8.65 → 0.69 |
| Side leaf, 5,000 | 5,001 → 0 | 30,978 → 19 | 21.11 → 0.69 |
| Side leaf, 20,000 | 20,002 → 0 | 123,132 → 19 | 68.06 → 0.71 |
| Side with child, 1,000 | 1,000 → 1,000 | 6,577 → 6,385 | 8.63 → 4.37 |
| Side with child, 5,000 | 5,001 → 4,001 | 30,978 → 24,447 | 21.18 → 15.39 |
| Side with child, 20,000 | 20,002 → 15,001 | 123,132 → 92,198 | 68.40 → 55.81 |
| 100th additional merge, 20,200 | 20,302 → 3 | 125,032 → 63 | 71.54 → 1.23 |
| Late join, 20,201 | 20,305 → 3 | 125,055 → 64 | 71.15 → 1.14 |
| Repeat repair, 20,201 | 0 → 0 | 232 → 17 | 5.61 → 0.77 |
| 500 new pairs, 20,000 | 20,002 → 20,002 | 135,292 → 135,517 | 74.14 → 98.82 |
| Same pairs, 20,002 | 20,005 → 3 | 135,311 → 12,719 | 74.21 → 34.58 |
| All 500 join, 20,201 | 21,305 → 1,300 | 146,730 → 24,510 | 105.42 → 48.87 |
| Batch profile, 97,000 | 2 → 2 | 896 → 145 | 6.61 → 4.03 |

Build a chain through 20,000 with a distinct zero-index call at each
non-genesis height, one result at height 1, and extra siblings just before
the three measured merges. Duplicate the first call on a branch off genesis.
Run with the duplicate as a leaf, then give that branch a child and repeat
the merges in order. Add 100 pairs of siblings, merging each pair immediately,
then join the side child at 20,201. Both queries added one alias there and
zero on retry. For the larger case add 500 independent sibling calls, each
with its own child, and matching results on the main chain. Include all
children in the last merge. Both queries added exactly 500 aliases. The
separate batch profile above added one alias.

The 500-pair cold walk cost more because it also wrote 1,000 checkpoints.
At the next merge it replaced them. At the join all retired. For one pair
with a child, two live rows remained after 100 unrelated merges. Consumed
checkpoints and resolved targets are removed opportunistically, so concurrent
locks can postpone cleanup. Allocated table and index space for one repeated
ID and two checkpoints was 24 KiB each, versus 24 KiB and 8 KiB for the
batch fixture without checkpoints. With 501 repeated IDs and 1,000 live
checkpoints, the relations occupied 80 KiB and 832 KiB after repeated trials,
including dead tuples. Deleting rows permits reuse, without shrinking files.
The new trigger took 50 ms of an 886 ms bulk insert of 20,000 calls and
18 ms of a 3,153 ms bulk insert of 75,000 calls in single instrumented loads.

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

[PR #19](https://github.com/asi-alliance/asi-chain-indexer/pull/19) reports
medians of five paired release runs at `464df47` with alternating order on
Linux x86-64, Rust 1.97.0, four Tokio workers and PostgreSQL 18.6 over a local
Unix socket with JIT disabled. The control build moves the deployment checks
and replay decode back inside the transaction, after the parent check as in
`bbc8f03`.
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

## Block traversal

The previous recursive union kept every distinct `(hash, depth)` pair until
the final sort. A block reached at many depths generated many rows and
repeated work for its neighbors. [Revision 20270101180000](../migrations/README.md#block-traversal)
keeps the first distance for each hash in a breadth-first queue. It trades a
lookup per expanded hash for predictable work on merging paths.

### Measurements

Each cell shows the median of three runs in separate read-only sessions,
before and after the migration. PostgreSQL 18.6 ran on Linux with three CPUs,
3 GiB of RAM, tmpfs storage, 256 MiB of shared buffers and 4 MiB of
`work_mem`. JIT and parallel query were off. The fixture has 2,001 blocks.
Each block points to its two immediate predecessors where available.

| Direction | Reachable | Rows before → after | Execution ms | Peak RSS MiB | Temp blocks read / written |
| --- | ---: | ---: | ---: | ---: | ---: |
| Ancestors | 500 | 63,000 → 500 | 309.0 → 19.0 | 35.6 → 26.2 | 633 / 1,264 → 0 / 0 |
| Ancestors | 1,000 | 251,000 → 1,000 | 1,247.4 → 32.3 | 65.5 → 26.4 | 2,520 / 5,038 → 0 / 0 |
| Ancestors | 2,000 | 1,002,000 → 2,000 | 5,224.1 → 58.3 | 187.9 → 26.9 | 20,111 / 30,167 → 0 / 0 |
| Descendants | 500 | 63,000 → 500 | 353.0 → 17.3 | 35.6 → 26.3 | 633 / 1,264 → 0 / 0 |
| Descendants | 1,000 | 251,000 → 1,000 | 1,132.7 → 29.8 | 65.6 → 26.8 | 2,520 / 5,038 → 0 / 0 |
| Descendants | 2,000 | 1,002,000 → 2,000 | 4,189.8 → 54.6 | 187.6 → 27.3 | 20,111 / 30,167 → 0 / 0 |

Rows count the recursive union output before and the helper's unique
discoveries after, excluding the input. Both queries return the same number
of blocks. The new walk also expands the input and examines 3,999 edges
for 2,000 reachable hashes. Temporary I/O uses 8 KiB PostgreSQL blocks.
RSS is the backend's Linux high-water mark including shared pages. It
cannot be summed across connections to estimate private memory.

On a linear chain of 2,000 edges both plans visited 2,000 rows and neither
spilled. The extra lookup overhead increased ancestor time from 7.6 to
56.9 ms. Descendants took 315.7 ms before and 54.6 ms after. Query plans,
cache state and graph shape affect these timings.

On a larger two-parent fixture at the 100,000-hash budget, the new ancestor
and descendant queries took 2.95 s and 2.79 s with peak RSS of 255.0 and
238.5 MiB respectively. Both read 2,921 and wrote 2,923 temporary blocks.
In a separate run a point read and a transaction inserting a block, parent
edge and cursor update finished while the ancestor query was still active.
Both directions failed at 100,001 reachable hashes even with `LIMIT 1`.

### Reproducing the comparison

Use disposable databases at revisions `20261230160800` and `20270101180000`.
Load the same rows into both. For the linear control keep only `j = 1`.

```sql
INSERT INTO public.blocks (block_hash, block_number, timestamp, proposer, finalization_status)
SELECT lpad(i::text, 64, '0'), i, i + 1000, 'v', 'finalized'
FROM generate_series(0, 2000) i;
INSERT INTO public.block_parents (block_hash, parent_hash, parent_index)
SELECT lpad(i::text, 64, '0'), lpad((i-j)::text, 64, '0'), j-1
FROM generate_series(1, 2000) i CROSS JOIN generate_series(1, 2) j WHERE i >= j;
ANALYZE public.blocks;
ANALYZE public.block_parents;
```

For `n` reachable blocks use start `n` for ancestors and `2000 - n` for
descendants. In a new backend for each sample, record `pg_backend_pid()`,
run the query and read `VmHWM` from `/proc/<pid>/status` before disconnecting.
Use execution time and root buffer counts from the plan. For the larger
fixture use heights 0 through 100,001 and append one more block with just
parent 100,001. Start at 100,000 for ancestors and 2 for descendants.

```sql
BEGIN READ ONLY;
SET LOCAL jit = off;
SET LOCAL work_mem = '4MB';
SET LOCAL max_parallel_workers_per_gather = 0;
SET LOCAL statement_timeout = '25s';
SELECT pg_backend_pid();
EXPLAIN (ANALYZE, BUFFERS, TIMING OFF, FORMAT JSON)
SELECT count(*), max(depth) FROM public.get_block_ancestors(lpad('2000', 64, '0'));
COMMIT;
```

## Deployment count triggers

Run against disposable PostgreSQL 18.6 with `pg_stat_statements` preloaded.
Use a loopback `INDEXER_STORAGE_TEST_ADMIN_URL` with permission to create
databases and the extension.

```sh
INDEXER_COUNT_BENCH=1 cargo test --release --locked deployment_count_benchmark -- --ignored --nocapture
```

The test uses `Store::index_block` with transfer extraction disabled, first
with the row trigger at schema `20261230160800`, then with statement triggers
at `20270101210035`. Each pair inserts distinct deployments into a new block
and moves them to a new sibling. The table shows medians of five warm pairs
per size, excluding sample zero. WAL covers the deployment upserts and their
triggers as measured by `pg_stat_statements`. Transaction latency covers the
whole block transaction. Update counts come from PostgreSQL relation statistics.

| Deploys | Operation | Block updates, row → statement | WAL bytes, row → statement | Transaction ms, row → statement |
| ---: | --- | ---: | ---: | ---: |
| 4 | Insert | 4 → 1 | 7,958 → 7,721 | 2.200 → 2.276 |
| 4 | Move | 8 → 2 | 7,658 → 7,184 | 2.196 → 2.631 |
| 512 | Insert | 512 → 1 | 1,105,580 → 1,051,135 | 55.188 → 33.556 |
| 512 | Move | 1,024 → 2 | 1,211,176 → 1,075,144 | 74.790 → 36.665 |
| 513 | Insert | 513 → 2 | 1,107,034 → 1,052,585 | 53.405 → 36.216 |
| 513 | Move | 1,026 → 4 | 1,214,510 → 1,078,284 | 74.383 → 39.837 |

The 513th deployment starts a second upsert. Small blocks saw little WAL
reduction and slightly higher median latency in this run. No lock waits were
observed in 533 row-trigger and 304 statement-trigger samples of the writer's
`pg_stat_activity` with a 1 ms pause between polls. This single-writer run
can miss brief waits. Separate concurrent tests deliberately block finalization
while moving 513 deployments and check the final counts and height summary.
