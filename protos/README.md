# Node wire profiles

`build.rs` compiles both protocol closures into descriptor sets and embeds them
in the Indexer binary. `NODE_PROTOCOL_PROFILE` selects one at runtime. Messages
from the two profiles must never share a descriptor pool or a process.

## `classic`

Root definitions synchronized with node development schemas by
[asi-chain-indexer-python#23](https://github.com/asi-alliance/asi-chain-indexer-python/pull/23).
Exact-transfer fields come from
[node #896](https://github.com/F1R3FLY-io/f1r3node-rust/pull/896) at
`92903a1d81c49fa0a035fb7ee729002e38428280`, as used by
[asi-chain-indexer-python#22](https://github.com/asi-alliance/asi-chain-indexer-python/pull/22).
The block-API missing-body split (`include_missing`, `BlockPrunedInfo`,
`BlockUnavailableInfo`) comes from
[node #1097](https://github.com/F1R3FLY-io/f1r3node-rust/pull/1097) merge
`01064378128be042b68cc33d9454770117bfbd6a`.

## `uint256`

All six definitions under `uint256/` are byte-preserved copies from
[node #881](https://github.com/F1R3FLY-io/f1r3node-rust/pull/881) final head
[`6233501064492d0cac9c7ebc598daf70c501a215`](https://github.com/F1R3FLY-io/f1r3node-rust/tree/6233501064492d0cac9c7ebc598daf70c501a215/models/src).
Five files come from `models/src/main/protobuf/`;
`scalapb/scalapb.proto` comes from `models/src/scalapb/scalapb.proto`. They
retain upstream notices and options. The same block-API missing-body split from
node #1097 is applied to both files, with field numbers and wire types copied
unchanged.

The `uint256` profile includes the reconciled contract from node #896 and #947:
transfer amounts use signed canonical `amountRaw` text at field 6, old field 3 is
reserved, and exact-transfer request flags are reserved or absent.
`BondInfo.stake` is string field 3, `DeployInfo.phloPrice` is string field 16 and
`Status.minPhloPrice` is string field 18. `DeployDataProto.phloPrice` is exactly
32 big-endian bytes at field 15, including pending deploys; `BondProto.stake`
uses the same encoding at field 3.

## Runtime rules

- Unsigned monetary strings and bytes are converted to checked arbitrary-precision
  integers. Conversions never pass through floating point.
- Other bytes keep their original handling (pending deployer and signature as
  hex). Compact signed attempts retain their text form, and unavailable
  summaries stay unknown.
- Replay reports determine successful ledger movements. Block, deploy and bond
  reads, both light-block streams, finalized snapshots, status and pending
  snapshots share the selected profile.
- The service performs no peer writes, deploy signing or stored node-state
  mutation.

Classic nodes use the legacy `classic` profile. Select it explicitly with
`NODE_PROTOCOL_PROFILE=classic`; the default is `uint256`. A runtime setting
alone cannot change compiled bindings, so rebuild the image when the vendored
definitions change. Profile selection does not select token precision; configure
`NATIVE_TOKEN_DECIMALS` separately and verify it against the observer at
startup.
