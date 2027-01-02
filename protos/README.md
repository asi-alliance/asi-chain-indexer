# Node gRPC schema

The Indexer embeds only the `uint256` schema. The observer and all validators
polled for pending deploys must use the same monetary field encodings.
Leave `NODE_PROTOCOL_PROFILE` unset or set it to `uint256`. Configure
[`NATIVE_TOKEN_DECIMALS`](../docs/configuration.md#observer-and-protocol)
separately. Networks with 8 and 18 decimals use the same protobuf definitions.

## `uint256`

The [vendored schema](uint256/) uses the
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

The schema reserves `TransferInfo` tag 3, `BlockQuery` tag 2 and
`LastFinalizedBlockQuery` tag 1. Exact transfer amounts require no opt-in.
The [decoder](../crates/indexer/src/node/schema.rs) rejects obsolete monetary
tags and malformed wire types on monetary fields. An empty or noncanonical
`amountRaw` string leaves the transfer amount unknown.

## Runtime rules

The schema includes `include_missing`, `BlockPrunedInfo` and
`BlockUnavailableInfo` from [node #1097](https://github.com/F1R3FLY-io/f1r3node-rust/pull/1097)
at [`01064378128b`](https://github.com/F1R3FLY-io/f1r3node-rust/commit/01064378128be042b68cc33d9454770117bfbd6a).
This lets the Indexer distinguish pruned block bodies from unavailable ones.

The decoder preserves unsigned amounts as exact integers and signed transfer
attempts as canonical decimal text. Pending deployers and signatures use
hexadecimal text. Only validated replay reports establish successful ledger
movements. The Indexer reads node state without signing deploys or writing
to the node.

## Building the descriptors

[The build script](../crates/indexer/build.rs) runs `protoc --include_imports`
on [`DeployServiceV1.proto`](uint256/DeployServiceV1.proto). The descriptor set
`uint256.pb` includes five local files and `google/protobuf/empty.proto`. Set
`PROTOC` to override the compiler path and `PROTOC_INCLUDE` if the standard
imports are outside its search path.

When refreshing the vendored schema, omit generator-specific options, preserve
the wire definitions and rebuild the binary to embed the updated descriptors.
