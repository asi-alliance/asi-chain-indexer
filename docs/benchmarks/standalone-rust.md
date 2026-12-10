# Standalone Rust Indexer catch-up benchmark

On a deterministic backlog of 1,000 deployments carrying 50,000 successful transfers, the Rust Indexer reached the committed PostgreSQL cursor in **28.7 s**. Python took **217.1 s**. These are medians over three paired runs on the same host.

## Median results

| Workload and service | Catch-up (s) | Deploys/s | Transfers/s | Indexer CPU (s) | Peak PSS (MiB) | PostgreSQL CPU (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 500 × 10 · Python | 27.44 | 18.2 | 182.2 | 22.60 | 292.6 | 7.87 |
| 500 × 10 · Rust | 3.64 | 137.5 | 1375.3 | 0.60 | 22.1 | 2.83 |
| 1,000 × 50 · Python | 217.09 | 4.6 | 230.3 | 167.23 | 381.9 | 64.64 |
| 1,000 × 50 · Rust | 28.69 | 34.9 | 1742.9 | 4.68 | 49.8 | 24.02 |

Each metric is the median of the three measurements for that service and workload. In the first column, workload means deployments × transfers per deployment. Transfers/s measures successful movements committed while replaying a fixed backlog. The historical chain TPS metric counts deployments using their own timestamps.

## Method

- Python 3.15.2 production image from `5493393442c7485b5888b467d7c0a28ae518098c`, running the Python replay decoder. Rust 1.97.0 release image from `b0bb0dc9cc80f82bd050f53163f843dc5620fef3`. Both ran the uint256 protocol profile with 18 native decimal places.
- WSL2 and Docker Desktop using Linux containers, Docker Engine 28.5.1 and Compose 2.40.3. Docker had eight logical CPUs and about 7.7 GiB of RAM available. Each Indexer and each PostgreSQL 18.6 container had a two-CPU quota.
- Each pair started with a deterministic local gRPC/HTTP observer, two fresh databases and genesis already indexed. Python and Rust ran sequentially, with their order reversed between pairs. The timer covered release of 20 non-genesis heights through the final cursor becoming visible in PostgreSQL. Database initialization, fixture generation and post-run comparisons were outside the timer.
- The sampler polled at 200 ms intervals. Indexer CPU sums user and system time across the service process tree. Peak PSS includes worker processes and apportions shared pages. PostgreSQL CPU is the change in its own cgroup CPU counter around the sampler run. No Hasura queries or rollup refreshes ran inside the timer.
- Each pair checked both final cursors, counts, and SHA-256 digests of the stable projections in [15 tables and views](../../tests/rust_runtime/compare.py). Eight contained data in this fixture: blocks, parent edges, deployments, transfers, native calls, native results, the native transfer lifecycle view, and balances. Validators, validator bonds, block validators, epoch transitions, network stats, pending deployments and native result aliases were empty on both sides. The fingerprints below cover the serialized gRPC block bodies and HTTP replay files in height order.
- The fixture consists of successful native transfers. Live observer replay latency, report mix, available cores, database storage and concurrent reads can change the throughput and memory profile.

| Workload | Fixture SHA-256 |
| --- | --- |
| 500 × 10 | `6369162e7bf61e60a25c226fb64d6aa66f890234d3510e52ad44bd0ab42f8139` |
| 1,000 × 50 | `56a891aa7cd8e3753ecf97913f64f034d5d2f943cbe6371b2957cabed497343b` |

## Individual measurements

Rows within a pair are in execution order.

| Workload and service | Catch-up (s) | Deploys/s | Transfers/s | Indexer CPU (s) | Peak PSS (MiB) | PostgreSQL CPU (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 500 × 10 · pair 1 · 1. Python | 27.44 | 18.2 | 182.2 | 22.60 | 293.4 | 7.87 |
| 500 × 10 · pair 1 · 2. Rust | 3.64 | 137.5 | 1375.3 | 0.56 | 22.1 | 2.70 |
| 500 × 10 · pair 2 · 1. Rust | 3.43 | 145.8 | 1458.2 | 0.60 | 22.6 | 2.83 |
| 500 × 10 · pair 2 · 2. Python | 28.36 | 17.6 | 176.3 | 23.92 | 292.5 | 7.89 |
| 500 × 10 · pair 3 · 1. Python | 26.02 | 19.2 | 192.1 | 21.96 | 292.6 | 7.04 |
| 500 × 10 · pair 3 · 2. Rust | 4.86 | 103.0 | 1029.5 | 0.80 | 21.8 | 3.34 |
| 1,000 × 50 · pair 1 · 1. Rust | 28.69 | 34.9 | 1742.9 | 4.68 | 58.4 | 24.02 |
| 1,000 × 50 · pair 1 · 2. Python | 236.45 | 4.2 | 211.5 | 183.46 | 382.8 | 72.14 |
| 1,000 × 50 · pair 2 · 1. Python | 217.09 | 4.6 | 230.3 | 167.23 | 379.4 | 64.64 |
| 1,000 × 50 · pair 2 · 2. Rust | 34.58 | 28.9 | 1445.8 | 5.90 | 49.8 | 33.11 |
| 1,000 × 50 · pair 3 · 1. Rust | 27.46 | 36.4 | 1820.8 | 4.48 | 49.2 | 23.44 |
| 1,000 × 50 · pair 3 · 2. Python | 207.90 | 4.8 | 240.5 | 158.99 | 381.9 | 61.16 |

## Peak TPS validation

A separate integration test queried historical peaks through SQL and anonymous Hasura on 65 Rust-written deployments across 62 seconds. Incremental refresh and a repeated refresh produced a one-second peak of 2 deployments and a sliding 60-second peak of 63 deployments (1.05 TPS). Restarting the process preserved the historical peak. The workload and expected values are in the [integration test](../../tests/rust_runtime/peak_tps.py).

[Build instructions and benchmark commands](../../rust/indexer/README.md#reproducing-the-service-comparison)
