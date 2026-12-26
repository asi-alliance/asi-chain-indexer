# Contributing

Create a feature branch from the latest `origin/dev` and open your pull request
against `dev`. Reserve `main` for release promotions from `dev`. Keep each change
focused, describe the behavior it changes, and include the commands you ran.

## Before opening a pull request

```sh
cargo fmt -- --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked --release
```

For storage, lifecycle, protocol or schema changes, also run the PostgreSQL
transaction and migration tests:

```sh
INDEXER_STORAGE_TEST_ADMIN_URL=postgres://postgres@127.0.0.1:5432/postgres \
  cargo test --locked --release -- --ignored
```

The admin URL must be a local role with `CREATEDB`. Tests create and drop
disposable databases; never point them at retained data.

## Data and protocol invariants

- Monetary values stay exact. Raw amounts are `uint256`-bounded and stored as
  `NUMERIC`; never introduce floats, implicit rounding or lossy JSON numbers.
- Keep per-row token precision and historical values unchanged across writes and
  repairs.
- Identify blocks by hash, keep every ordered DAG parent edge, and allow multiple
  siblings per height.
- Pending, inclusion, execution and finality are separate states.
- Native transfers come from validated, phase-marked execution reports. Missing
  or incompatible reports must not become successful zero-transfer results.
- Node access stays read-only. Do not add signing, funding, transfers, proposal
  calls or state deletion.
- Preserve the schema contract in `migrations/`. This repository is the canonical
  home of the schema: add a new forward-only revision, never edit an applied file
  or the baseline, and update the startup validation when the writer depends on a
  new object.

## Documentation

Update the README, `docs/configuration.md` or `migrations/README.md` when a change
affects operators. Check links and claims against the code and configuration
rather than another branch.

## License

By contributing you agree that your changes are licensed under the Apache
License 2.0.
