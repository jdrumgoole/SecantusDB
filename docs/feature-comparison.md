# Feature comparison

A feature matrix: **MongoDB** (`mongod` 8.2, the reference) against
SecantusDB's MongoDB server, **`secantusd-mdb`**. Both run on the WiredTiger
storage engine; SecantusDB vendors the version `mongod` 8.2 ships.

The machine-checked statement of conformance is the
[validation reports](validation-summary.md): the MongoDB drivers' own test
suites (pymongo, Go, Node, Java, Kotlin, Ruby, Rust, PHP library and
extension, C, C++, .NET) run unmodified against the server. This page is the
readable summary: which features the server implements and where it differs
from `mongod`. The complete lists of commands, operators and stages are in the
[MongoDB server reference](mongodb-reference.md).

Legend: ✅ supported · ⚠️ partial (see note) · ❌ not supported.

## At a glance

| | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| What it is | `mongod` | a single-node MongoDB-protocol database server, written in Rust, in one self-contained binary (a beta) |
| Install | a `mongod` installation | `pip install SecantusDB`, the `secantus-mdb` crate (crates.io), or a release archive |
| Run | daemon | `secantusd-mdb` daemon; in-process from Rust (`secantus_mdb::Server`) or from Python (`secantusdb.MongoServer()`) |
| pymongo's own suite | 100% by definition | **99.5%** (1020 pass / 5 fail) |
| Version | 8.2.x | reports `8.2.11` in `buildInfo.version`; its own version line is `0.5.3-beta.N` (`buildInfo.secantusVersion`) |

## Deployment and topology

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| Single node | ✅ | ✅ answers as the primary of a one-member replica set named `secantus`; `--standalone` answers as a standalone |
| Embedded in-process (no separate process) | ❌ | ✅ from Rust (`secantus_mdb::Server`) and from Python (`MongoServer()` runs in-process by default; `MongoServer(embedded=False)` runs the binary as a child process) |
| Storage engine | WiredTiger | WiredTiger (vendored, the version `mongod` 8.2 ships) |
| In-memory mode | enterprise only | ❌ |
| Replica sets (several members, elections) | ✅ | ❌ single node by design |
| Sharding / `mongos` | ✅ | ❌ |
| Windows / macOS / Linux | ✅ | ✅ binaries for Linux x86_64, macOS arm64 and Windows x86_64; other platforms through `cargo install` |

## Wire protocol

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| `OP_MSG` (incl. kind-1 document sequences) | ✅ | ✅ |
| Legacy `OP_QUERY` handshake | ✅ | ✅ |
| `OP_COMPRESSED` (`snappy`, `zstd`, `zlib`) | ✅ | ✅ |
| Wire-valid error replies (`ok: 0`, `code`, `codeName`) | ✅ | ✅ |
| Unknown command → `CommandNotFound` (59), connection survives | ✅ | ✅ |

## Commands

`listCommands` reports 126 commands: CRUD, cursors, `aggregate`, `explain`,
collection and index DDL, diagnostics, sessions and transactions, users and
roles, and the replica-set commands of the one-member set. The
[reference](mongodb-reference.md#commands) lists them all. An unknown command
gets error 59 (`CommandNotFound`). The differences from `mongod`:

| Command | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| `mapReduce` | ⚠️ deprecated | ❌ with JavaScript functions: error 31264, as `mongod --noscripting` |
| `replSetGetStatus`, `replSetStepDown` and the other `replSet*` commands | ✅ | ⚠️ answer for the one-member set |
| Atlas Search index commands (`createSearchIndexes`, …) | Atlas only | ❌ answer as a `mongod` without Atlas |
| Sharding commands | ✅ | ❌ error 59 |
| `secantusAdmin.*` (backup archives, oplog and TTL pruning; SecantusDB's own) | n/a | ✅ see [Backup and recovery](recovery.md) |

## Query operators

Supported: every comparison, logical, element, evaluation, array, bitwise and
geospatial operator in the [reference](mongodb-reference.md#query-operators).

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| `$where` (JavaScript) | ✅ | ❌ error 6108304 |
| `$text` | ✅ | ❌ error 27 |
| `$jsonSchema` | ✅ | ✅ |
| An unknown operator | error 2 | error 2 |

## Update operators

No known differences from `mongod`'s operator list: the field and array
operators, the `$each` / `$position` / `$slice` / `$sort` modifiers,
positional `$` / `$[]` / `$[<identifier>]` with `arrayFilters`, and
pipeline-form updates. See the
[reference](mongodb-reference.md#update-operators).

## Aggregation stages

Supported stages are listed in the
[reference](mongodb-reference.md#aggregation-stages); [Aggregation](aggregation.md)
has notes on the ones with options worth knowing.

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| `$search` / `$searchMeta` / `$vectorSearch` / `$listSearchIndexes` | Atlas only | ❌ error 31082, as a `mongod` without Atlas |
| `$shardedDataDistribution` / `$listClusterCatalog` | ✅ | ❌ error 40324 |
| `$densify` over a numeric field | ✅ | ✅ |
| `$densify` over a date field (`range.unit`) | ✅ | ❌ error 2, `aggregation pipeline uses a stage or operator not supported by the Rust server` |
| A leading `$match` served by an index | ✅ | ✅ |
| `$sort` + `$limit` as one top-k sort | ✅ | ✅ |
| `$lookup` through an index on the foreign field | ✅ | ✅ |
| An unknown stage | error 40324 | error 40324 |

## `$group` accumulators and window functions

Supported accumulators and window functions are listed in the
[reference](mongodb-reference.md#group-accumulators).

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| `$median` / `$percentile` (`method: "approximate"`) | ✅ | ✅ `mongod`'s t-digest |
| `$accumulator` (JavaScript) | ✅ | ❌ error 31264 |
| Range windows with a time unit up to `week` | ✅ | ✅ |
| An unknown accumulator | error 15952 | error 15952 |

## Expression operators

Supported operators and variables are listed in the
[reference](mongodb-reference.md#expression-operators).

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| `$function` (JavaScript) | ✅ | ❌ error 31325, `Unknown expression $function` |
| `$meta: "textScore"` | ✅ with a text index | ❌ no text indexes |
| An unknown operator in `$project` | error 31325 | error 31325 |
| An unknown operator in a query `$expr` | error 168 | error 168 |

## Indexes

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| Single-field and compound, mixed ascending / descending | ✅ | ✅ |
| Unique (E11000 duplicate-key message) | ✅ | ✅ |
| Sparse | ✅ | ✅ |
| Partial (`partialFilterExpression`) | ✅ | ✅ |
| TTL (`expireAfterSeconds`, 60-second monitor) | ✅ | ✅ |
| Multikey (array) | ✅ | ✅ |
| Collation, including `numericOrdering` and locale tailoring | ✅ | ✅ the ICU 57.1 `mongod` links |
| Hidden | ✅ | ✅ |
| `2dsphere` (S2 cells) / `2d` (geohash) | ✅ | ✅ |
| Hashed | ✅ | ✅ |
| Wildcard (`$**`, `wildcardProjection`) | ✅ | ✅ |
| Text | ✅ | ❌ error 67 |
| `hint` (name, key pattern, `{$natural: ±1}`) | ✅ | ✅ |
| `explain` (`winningPlan`, `rejectedPlans`, `executionStats`) | ✅ | ✅ see [Indexes](indexes.md#explain) |

## Collections

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| Capped collections (FIFO eviction, tailable cursors) | ✅ | ✅ |
| Timeseries collections | ✅ | ✅ |
| Clustered collections (`{_id: 1}`) | ✅ | ✅ |
| Schema validation (`validator`, `validationLevel` / `validationAction`) | ✅ | ✅ |
| Views (`viewOn` + pipeline, incl. views-on-views) | ✅ | ✅ |

## Change streams

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| Collection / database / cluster scope | ✅ | ✅ |
| `fullDocument: updateLookup` / `whenAvailable` / `required` | ✅ | ✅ |
| Pre-images (`fullDocumentBeforeChange`) | ✅ | ✅ |
| `resumeAfter` / `startAfter` / `startAtOperationTime` | ✅ | ✅ |
| `showExpandedEvents` (DDL events) | ✅ | ✅ |
| `$changeStreamSplitLargeEvent` | ✅ | ✅ |
| Invalidate on drop / dropDatabase / rename | ✅ | ✅ |
| Resume token format | KeyString | ✅ `mongod` 8.2's KeyString form; the server resumes from a token `mongod` made |

## Transactions and sessions

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| Multi-document transactions | ✅ | ✅ with the default replica-set persona (not `--standalone`) |
| `commitTransaction` / `abortTransaction` | ✅ | ✅ |
| Write concern | ✅ | ⚠️ `w: 1`, `w: "majority"` and `j` for the one member; `w: 2` or more is error 100 |
| Read concern | ✅ | ✅ `local`, `available`, `majority`, `linearizable`, `snapshot`; see the [reference](mongodb-reference.md#sessions-transactions-and-concerns) |
| Retryable writes | ✅ | ✅ |
| Logical sessions (`startSession`, `endSessions`, `refreshSessions`, `killSessions`) | ✅ | ✅ |

## Authentication and transport security

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| SCRAM-SHA-256 / SCRAM-SHA-1 | ✅ | ✅ both created for every user by default |
| MONGODB-X509 | ✅ | ✅ |
| TLS / mutual TLS (client-certificate verification) | ✅ | ✅ (rustls) |
| RBAC: built-in roles, custom roles, grant / revoke, privileges | ✅ | ✅ |
| LDAP / Kerberos / PLAIN / MONGODB-AWS / MONGODB-OIDC | ✅ (some enterprise) | ❌ |
| Internal cluster authentication (keyfile) | ✅ | ❌ |
| Queryable Encryption | ✅ | ❌ |

## Backup and point-in-time recovery

| Feature | MongoDB | `secantusd-mdb` |
| --- | --- | --- |
| Oplog (single node, held to a size, pruned) | ✅ | ✅ |
| Hot backup archive | ✅ (backup cursor / ops tooling) | ✅ `secantusAdmin.backupArchive` |
| Restore an archive | ✅ | ✅ `secantusAdmin.restoreArchive` |
| Point-in-time restore (oplog replay) | ✅ (ops tooling) | ✅ the `secantusd-mdb restore` command line; there is no wire command for it |

See [Backup and recovery](recovery.md).

## The PostgreSQL server

The PostgreSQL wire protocol is served by a separate binary,
**`secantusd-pg`**, over the same WiredTiger storage format. `secantusd-mdb`
speaks no SQL. See [SQL / PostgreSQL interface](sql.md).

## Out of scope by design

Anything that depends on a cluster is out of scope: replica sets of more than
one member, elections, sharding, a cross-node oplog. Not implemented:
server-side JavaScript (`$where`, `$function`, `$accumulator`, `mapReduce`
with JavaScript functions), text indexes and `$text`, Atlas Search and Vector
Search, and LDAP / Kerberos / AWS / OIDC authentication. See
[Compatibility](compatibility.md) for the error each one gets and
[the validation reports](validation-summary.md) for the machine-checked
conformance numbers.
