# Dependency maintenance

The supported runtime and CI baseline is CPython 3.15.2 on Linux.
The indexer requires the native `_decimal` module for exact conversion of large
signed integers. The official Python image includes it. For a local Python
installation, verify it with `python -c 'import _decimal'`.
CI asserts the native module in the unit-test container and in the built production
image. The unit job also fails when `Dockerfile`, this file or `README.md` does not
reference the interpreter version it runs on, so bump them together with the
workflow container.
Unit CI additionally runs the `uint256` profile in `python:3.14.10-slim-bookworm`
as a separate transitional job while the 3.15.2 upgrade is validated.
`requirements.txt` contains direct runtime pins; `requirements-dev.txt` adds the
gRPC generator and test/development tools. The development resolution is constrained
by the runtime lock so both environments use the same runtime versions.

Install with `python -m pip install --require-hashes -r requirements.lock` for
production or `-r requirements-dev.lock` for development. `requirements-test.txt`
is a compatibility entry point for the development lock.

Regenerate both locks inside `python:3.15.2-slim-bookworm`, from the repository root:

```sh
python -m pip install pip-tools==7.6.2
pip-compile --generate-hashes --allow-unsafe --strip-extras -o requirements.lock requirements.txt
pip-compile --generate-hashes --allow-unsafe --strip-extras -o requirements-dev.lock requirements-dev.txt
```

Review the resolved versions and hashes. Regenerate both locks after editing pins.
These locks are resolved for Python 3.15/Linux; regenerate and validate for a different
platform. They pin Python packages, not Debian repositories or the container base digest.

`docker build -t asi-indexer:local .` builds the production target without test
packages. `docker build --target test -t asi-indexer-tests:local .` includes the
locked tools for integration tests. Both targets use freshly generated stubs;
local virtual environments and stubs are excluded from the build context.

## Rust dependencies and CI

The standalone service and optional Python replay extension each have a committed Cargo lockfile. Build with Rust 1.97.0 and `--locked`. The service compiles both vendored protobuf profiles. Its SQLx features select PostgreSQL, JSON, timestamps and the Tokio/rustls runtime.

The Rust dependency audit checks both lockfiles against the current RustSec advisory database on pull requests, manual runs and a weekly schedule. The workflow verifies the pinned audit executable's SHA-256, records the advisory database revision and fails on a vulnerability. Reproduce the dependency checks from the repository root with `cargo-audit` installed.

```sh
cargo audit --file rust/indexer/Cargo.lock
cargo audit --file rust/transfer-reports/Cargo.lock
```

The [Rust CI workflow](.github/workflows/rust-indexer.yml) checks formatting, Clippy, release tests, PostgreSQL transactions, image startup, crash recovery and Python parity. The [audit workflow](.github/workflows/rust-audit.yml) defines the tool version and checksum. The [runtime guide](rust/indexer/README.md) includes the larger catch-up benchmarks.
