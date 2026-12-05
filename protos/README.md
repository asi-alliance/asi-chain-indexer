# Node wire profiles

Generate each profile as a complete set with `scripts/generate-protos.py`.
The generated directory is ignored and includes a build-profile marker.
Never mix messages from different profiles in one descriptor pool or process.

- `classic`: root definitions synchronized with node development schemas by
  indexer #23; exact-transfer fields from node #896 at
  `92903a1d81c49fa0a035fb7ee729002e38428280`, as used by indexer #22.
- `uint256`: all six definitions under `uint256/` are byte-preserved copies from
  [node #881](https://github.com/F1R3FLY-io/f1r3node-rust/pull/881) final head
  [`6233501064492d0cac9c7ebc598daf70c501a215`](https://github.com/F1R3FLY-io/f1r3node-rust/tree/6233501064492d0cac9c7ebc598daf70c501a215/models/src).
  Five files come from `models/src/main/protobuf/`; `scalapb/scalapb.proto`
  comes from `models/src/scalapb/scalapb.proto`. They retain upstream notices
  and options and are regenerated together with the locked generator.

- `cost-accounted-rho`: all six definitions under `cost-accounted-rho/` come from
  [node #216 at `1b5a92f13ca7e23605150aa66fd795a36a7ae8f1`](https://github.com/F1R3FLY-io/f1r3node-rust/tree/1b5a92f13ca7e23605150aa66fd795a36a7ae8f1/models/src).
  This is the previous handoff schema baseline. Final acceptance and the next
  node pin remain pending. The profile uses `cosigners` at field 14 and
  `parameters` at field 22. Classic and uint256 schemas use different definitions.
  Pending offers use their canonical `deployId`. The first `allOf` member supplies
  the displayed deployer. Empty or threshold-only policies have no inferred deployer.
  Legacy pending entries retain their signature and deployer fields.
  This profile has no `exactTransferAmounts` flags or `amountRaw` wire field.
  Available int64 summaries retain their value. The ambiguous `-1` summary stays
  unknown. Successful transfer records still require USER execution events.
  Cost settlement receipts alone do not identify token movements.

The uint256 profile includes #896/#947's reconciled contract: transfer amounts
use signed canonical `amountRaw` text at field 6, old field 3 is reserved, and
exact-transfer request flags are reserved/absent. BondInfo.stake is string field 3;
DeployInfo.phloPrice is string field 16; Status.minPhloPrice is string field 18.
DeployDataProto.phloPrice is exactly 32 big-endian bytes at field 15, including
pending deploys; BondProto.stake uses the same encoding at field 3.

The indexer converts unsigned monetary strings/bytes to checked Python integers.
Other bytes retain their original handling (pending deployer/signature as hex).
Compact signed attempts retain text, and unavailable summaries stay unknown.
Replay reports still determine successful ledger movements. Block/deploy/bond
reads, both light-block streams, finalized snapshots, status and pending snapshots
share the selected definitions. Report event definitions and typed parameters
(including `big_int_value`) come from the same pinned set. No peer writes, deploy
signing or stored-node-state migration are performed by the indexer.

Select `NODE_PROTOCOL_PROFILE=uint256` for generation/build and runtime together.
Default `classic` remains compatible with the pre-#881 contract; an explicit
profile does not select token precision or the separate cost-accounting schema.
See the main README for SQL migration 004 and the remaining live acceptance gate.

Select `NODE_PROTOCOL_PROFILE=cost-accounted-rho` for cost-accounting generation,
Docker builds, and runtime. The existing migrations, including 004, also apply.
This profile adds no database migration. Unset recursive signature messages retain
presence checks. A profile change requires regenerated bindings and a rebuilt image.

## ca-canary

The six definitions in `ca-canary/` are byte-preserved copies from merged node
[`9593b72777031d86d6d9a182da346dc136c5c389`](https://github.com/F1R3FLY-io/f1r3node-rust/tree/9593b72777031d86d6d9a182da346dc136c5c389/models/src).
Select `NODE_PROTOCOL_PROFILE=ca-canary` for generation, builds and runtime.
The profile uses the existing uint256 monetary decoder and signature-based deploy
identity. It does not use the old cost-accounted-rho authorization or deploy-ID fields.
The existing database migrations apply; this profile adds no database migration.

Protocol 7 does not provide non-genesis replay reports at this pin. The node's
receipt endpoint supplies execution outcome and event count, but no native-transfer
addresses, amounts or phase-marked events. The indexer therefore retains its
existing retry behavior when reports are unavailable. It must not infer successful
transfers from terms, receipts, fees or an empty compact transfer list.
Full transfer-history ingestion requires an upstream API for canonical execution
events or equivalent authoritative native movements, including execution identity
and finality. Selecting this profile alone does not complete that live acceptance.

The canary decoder accepts phase-marked canonical reports for the native
`rho:rev:wallet` interface: fixed private channel byte `69`, method `"transfer"`,
the tuple `(payer, recipient, amount)`, and a result channel. Only a successful
result from a committed user execution creates a ledger movement. Rejected calls,
pending calls, later results, rollback and retry use the existing lifecycle logic.
Other wallet commands and settlement charges do not become user transfers.

Deployer IDs resolve to the existing ASI address format. Custody slots and compound
owners use `wallet:<hex>` identifiers, where the hex value is the node's canonical
wallet-channel hash. These identify native wallets; they are not base58 addresses
accepted by the address-balance endpoint. This distinction prevents a bridge's
private-name wallet from being confused with an address derived from that name.
The decoder needs no database migration.

Local verification used the cached test runtime with freshly generated bindings:
292 tests passed with PostgreSQL 18.6 and Hasura 2.51.4; 59 tests for other profiles
were skipped. Unit regression runs passed 201 classic, 185 uint256, and 178
cost-accounted-rho tests. The SQL amount checks also passed. These results verify
decoding and persistence; live acceptance must use a merged canary revision that
contains the reporting repair.
