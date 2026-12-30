# Node wire profiles

`build.rs` compiles four independent descriptor sets and embeds them in the
Indexer binary. `NODE_PROTOCOL_PROFILE` selects one at runtime. Each profile has
its own descriptor pool because the packages reuse names with different tags
and field types.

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

## ca-canary

The six files under `ca-canary/` match [protocol 7 at 9593b7277](https://github.com/F1R3FLY-io/f1r3node-rust/tree/9593b72777031d86d6d9a182da346dc136c5c389/models/src).
Select `NODE_PROTOCOL_PROFILE=ca-canary` for this API. Monetary fields use
the `uint256` encoding above. Pending identity comes from the signature.
The validator reader calls `getBonds` and `getActiveValidators` together
through `/api/explore-deploy` because the pinned PoS contract lacks the
delegation getter used by `/api/validators`. An invalid or unavailable
snapshot leaves active membership unknown.

The replay decoder recognizes `rho:rev:wallet` on private channel byte
`0x45`. A user call supplies `"transfer"`, a tuple of payer, recipient and
amount, and a return channel. The native wallet wraps a successful transfer
result in `(true, Nil)` and returns `(false, GString(message))` on refusal.
A bare `Nil` is invalid. A refusal records a failed result without a movement.
If a wallet request supplies no numeric amount, `requested_amount` is the
empty string in the non-null text column. Such a request can only be refused.
A failed deploy contributes no user movements.
The legacy vault still requires its boolean result tuple. To match replies
across blocks, the Indexer prefixes the stored wallet return channel with
`wallet:` and keeps the existing vault channel encoding.
Deployer IDs resolve to ASI addresses. Private slots and compound owners
use `wallet:<hex>`, the canonical wallet channel hash. These identifiers
can appear in transfer history but cannot be passed to the vault balance API.

At height zero, the Indexer reads complete successful `rho:rev:genesis`
mint batches and stores the liquid allocations separately from validator
bonds. Both the original integer amounts and wide amounts with the `n` suffix
are supported. Wallet addresses must be unique across batches. Sorting
addresses keeps allocation IDs stable across repairs.

A wallet reply describes execution. Settlement also requires admission and
a positive merge verdict, as checked by
[`kept_transfers`](https://github.com/F1R3FLY-io/f1r3node-rust/blob/9593b72777031d86d6d9a182da346dc136c5c389/casper/src/rust/v6/settle.rs).
Only enable extraction with a reporting source that supplies phase-marked
events for settled outcomes and excludes discarded journal entries. The
decoder cannot reconstruct a merge verdict from an acknowledgement.

The pinned observer lacks non-genesis Protocol 7 replay reports. A missing
required report blocks synchronous indexing. With durable replay, the block
cursor can advance while transfer coverage remains incomplete. Receipts,
fee events and compact summaries alone cannot establish a user transfer
or the exact charge. See [upstream #1556](https://github.com/F1R3FLY-io/f1r3node-rust/issues/1556)
and [upgrade instructions](../docs/configuration.md#protocol-7-setup-and-upgrades).
With `ENABLE_ASI_TRANSFER_EXTRACTION=false`, block indexing can proceed
without reports. The source fallback and `backfill-transfer-intents` only
recognize legacy ASIVault templates. Protocol 7 `w!("transfer", ...)` calls
produce no transfer rows in this mode.

## cost-accounted-rho

The six files under `cost-accounted-rho/` match the [earlier funded-offer API at 1b5a92f](https://github.com/F1R3FLY-io/f1r3node-rust/tree/1b5a92f13ca7e23605150aa66fd795a36a7ae8f1/models/src).
This profile uses field 14 for cosigners and 22 for deploy parameters. A pending
offer uses its hex `deployId` and the first `allOf` member's public key.
With no such member the deployer stays empty. Entries without an ID retain
the original signature and deployer.

This API predates `include_missing` on height queries and the exact-transfer
request flag. Compact transfer amounts use signed 64-bit integers. The
ambiguous `-1` sentinel stays unknown. Offered deploys use the same execution
and result checks as other deploys. Both CA profiles use the existing schema.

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
