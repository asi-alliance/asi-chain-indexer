# Node wire profiles

Set `NODE_PROTOCOL_PROFILE` to match the observer. The binary embeds both
profiles and selects one at startup. Configure
[`NATIVE_TOKEN_DECIMALS`](../docs/configuration.md) separately. The Indexer
checks the configured precision against the observer and assumes eight decimals
if the observer reports neither a token name nor a symbol.

## `uint256`

The [default profile](uint256/) uses the
[node definitions at `623350106449`](https://github.com/F1R3FLY-io/f1r3node-rust/tree/6233501064492d0cac9c7ebc598daf70c501a215/models/src/main/protobuf)
in [node #881](https://github.com/F1R3FLY-io/f1r3node-rust/pull/881).
That revision includes exact transfer amounts from
[node #896](https://github.com/F1R3FLY-io/f1r3node-rust/pull/896) and the separate
HTTP price changes from [node #947](https://github.com/F1R3FLY-io/f1r3node-rust/pull/947).

| gRPC field | Tag | Encoding |
| --- | ---: | --- |
| `TransferInfo.amountRaw` | 6 | Signed decimal string |
| `BondInfo.stake` | 3 | Unsigned decimal string |
| `DeployInfo.phloPrice` | 16 | Unsigned decimal string |
| `Status.minPhloPrice` | 18 | Unsigned decimal string |
| `DeployDataProto.phloPrice` | 15 | 32 big-endian bytes, including pending deploys |
| `BondProto.stake` | 3 | 32 big-endian bytes |

This profile reserves `TransferInfo` tag 3, `BlockQuery` tag 2 and
`LastFinalizedBlockQuery` tag 1. Exact transfer amounts require no opt-in.

## `classic`

Use `NODE_PROTOCOL_PROFILE=classic` for observers with `int64` stakes and
phlo prices. The files in this directory derive from the
[node definitions at `e6ecf23814a3`](https://github.com/F1R3FLY-io/f1r3node-rust/tree/e6ecf23814a306e4ad9850ea44fc753f40966db8/models/src/main/protobuf)
with the exact-transfer fields from [node #896](https://github.com/F1R3FLY-io/f1r3node-rust/pull/896)
at [`92903a1d81c4`](https://github.com/F1R3FLY-io/f1r3node-rust/tree/92903a1d81c49fa0a035fb7ee729002e38428280/models/src/main/protobuf).

The [gRPC client](../crates/indexer/src/node/rpc.rs) sets `exactTransferAmounts`
on `getBlock` and `lastFinalizedBlock`. If `TransferInfo.amountRaw` is empty,
the Indexer falls back to `amount` at tag 3. The sentinel `-1` means the amount
is unknown.

## Runtime rules

Both profiles support `include_missing`, `BlockPrunedInfo` and
`BlockUnavailableInfo` from [node #1097](https://github.com/F1R3FLY-io/f1r3node-rust/pull/1097)
at [`01064378128b`](https://github.com/F1R3FLY-io/f1r3node-rust/commit/01064378128be042b68cc33d9454770117bfbd6a).
This lets the Indexer distinguish pruned block bodies from unavailable ones.

The [decoder](../crates/indexer/src/node/schema.rs) preserves unsigned amounts
as exact integers and signed transfer attempts as canonical decimal text.
Invalid transfer summaries stay unknown. Pending deployers and signatures
use hexadecimal text. Only validated replay reports establish successful
ledger movements. The Indexer reads node state without signing deploys or
writing to the node.

## Building the descriptors

[The build script](../crates/indexer/build.rs) runs `protoc --include_imports`
separately on [classic](DeployServiceV1.proto) and [uint256](uint256/DeployServiceV1.proto).
Each profile uses five local files and `google/protobuf/empty.proto`. Set
`PROTOC` to override the compiler path and `PROTOC_INCLUDE` if the standard
imports are outside its search path.

The profiles share package and message names but differ in field numbers and
types. Keep their descriptor pools separate. When refreshing the vendored
schemas, omit generator-specific options, preserve the wire definitions and
rebuild the binary to embed the updated descriptors.
