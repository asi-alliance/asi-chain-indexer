# Contributing

Create a feature branch from the latest `origin/dev` and open your pull request
against `dev`. Reserve `main` for release promotions from `dev`. Keep each change
focused, describe the behavior it changes, and include the commands you ran.

## Before opening a pull request

Use the [pinned Rust toolchain](rust-toolchain.toml), `protoc` and the standard
protobuf includes. Run the same workspace checks as [CI](.github/workflows/ci.yml)
from the repository root.

```sh
cargo fmt --all -- --check
cargo clippy --locked --release --workspace --all-targets -- -D warnings
cargo test --locked --release --workspace
```

For storage, lifecycle, protocol or schema changes, also run the transaction
and migration tests. CI uses PostgreSQL 18.6. Use a local test instance with a
role that has `CREATEDB`. The tests create and drop disposable databases.
Keep them separate from retained data.

```sh
INDEXER_STORAGE_TEST_ADMIN_URL=postgres://postgres@127.0.0.1:5432/postgres \
  cargo test --locked --release --workspace -- --ignored
```

To replay an existing storage fixture, set
`INDEXER_STORAGE_REFERENCE_FIXTURE` to the path of a JSON file for
`storage::tests::postgres_atomicity_and_dag`. The test checks block outcomes
and stored rows against the fixture. Unset the variable for the regular DAG
and atomicity checks.

## Data and protocol invariants

- Monetary values stay exact. Raw amounts are `uint256`-bounded and stored as
  `NUMERIC`. Never introduce floats, implicit rounding or lossy JSON numbers.
- Preserve the [`uint256` gRPC schema](protos/README.md). When changing a
  definition, check field numbers and wire types, record its source and
  test the same schema with both 8 and 18 native token decimals.
- Keep per-row token precision and historical values unchanged across writes and
  repairs.
- Identify blocks by hash, keep every ordered DAG parent edge, and allow multiple
  siblings per height.
- Pending, inclusion, execution and finality are separate states.
- Confirm native transfers only from validated, phase-marked execution reports.
  A missing or incompatible report cannot establish a zero-transfer result.
  Store source-derived transfer requests as [unverified](README.md#unverified-transfers).
- Node access stays read-only. Do not add signing, funding, transfers, proposal
  calls or state deletion.
- Add and register a [forward migration](migrations/README.md#forward-changes)
  for schema changes. Keep the baseline and applied revisions intact. Update
  startup validation when the writer depends on a new object.

## Documentation

For changes that affect operators, update the [README](README.md),
[configuration reference](docs/configuration.md) or
[migration guide](migrations/README.md) as appropriate. Check links and claims
against the code and configuration on your branch.

## License

By contributing you agree that your changes are licensed under the Apache
License 2.0.
