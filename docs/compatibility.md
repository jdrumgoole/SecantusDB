# Compatibility

The MongoDB server, `secantusd-mdb`, is held to **`mongod` 8.2** and measured
against `mongod` 8.2.11. The conformance target is **`pymongo`**: for an
operation the server supports, a `pymongo` client should not be able to tell
it apart from `mongod`, including error codes and messages.

This page says where the server differs from a `mongod` deployment. It does
not repeat the lists of what is supported:

- [MongoDB server reference](mongodb-reference.md): every command, operator,
  stage, index kind and collection kind the server accepts, and the error each
  unsupported one gets.
- [Feature comparison](feature-comparison.md): the same surface as a matrix
  against `mongod`.
- [Validation reports](validation-summary.md): the MongoDB drivers' own test
  suites, run unmodified against the server.
- [`tasks/backlog-rust-mongodb.md`](https://github.com/jdrumgoole/SecantusDB/blob/main/tasks/backlog-rust-mongodb.md):
  the open divergences, each with a failing test.

The PostgreSQL server, `secantusd-pg`, is a separate binary with its own
conformance target; see [SQL / PostgreSQL interface](sql.md).

## Single node by design

The server is one process serving one store. It answers `hello` as the
primary of a one-member replica set named `secantus`, which is what lets
drivers open change streams and run transactions against it. There are no
other members, no elections and no sharding.

| Consequence | Behaviour |
| --- | --- |
| Write concern `w: 1`, `w: "majority"`, `j: true` | Honoured for the one member. |
| Write concern `w: 2` or more | Error 100, `Not enough data-bearing nodes`, as on a one-member `mongod` set. |
| `replSetGetStatus` | Reports one member, in state `PRIMARY`. |
| The oplog | A real collection, `local.oplog.rs`; see [Change streams](change-streams.md). |
| Sharding stages and commands | Refused; see the reference. |

## Not supported

| Feature | What the server answers |
| --- | --- |
| Server-side JavaScript: `$where` | Error 6108304, `no globalScriptEngine in $where parsing` |
| `$function` | Error 31325, `Unknown expression $function` |
| `$accumulator`, `mapReduce` with JavaScript functions | Error 31264, `Cannot run server-side javascript without the javascript engine enabled` |
| Text indexes | Error 67 on `createIndexes`: `text indexes (field "<f>") are not supported by the Rust storage engine yet` |
| `$text` | Error 27, `text index required for $text query` |
| `$search`, `$searchMeta`, `$vectorSearch`, search indexes | Error 31082, as on a self-managed `mongod` without Atlas |
| `$densify` over a date field (a `range` with a `unit`) | Error 2, `aggregation pipeline uses a stage or operator not supported by the Rust server`. Numeric `$densify` works. |
| LDAP, Kerberos (GSSAPI), `MONGODB-AWS`, `MONGODB-OIDC`, keyfile cluster authentication | Not offered. SCRAM-SHA-256, SCRAM-SHA-1 and `MONGODB-X509` are; see [Authentication](authentication.md). |
| Queryable Encryption (`encryptedFields`) | `create` refuses the field (40415) |

The JavaScript answers are the ones `mongod --noscripting` gives: there is no
JavaScript engine in the server.

An unknown command gets error 59 (`CommandNotFound`), an unknown aggregation
stage 40324, an unknown expression operator 31325 in a `$project` and 168 in a
query `$expr`, an unknown query operator 2, and an unknown accumulator 15952.
The connection stays open after each.

## Diagnostic commands

| Command | Behaviour |
| --- | --- |
| `buildInfo` | `version` is `"8.2.11"`, the `mongod` version the server is held to; drivers gate features on it. The server's own version is in `secantusVersion` (for example `"0.5.3-beta.199"`). |
| `serverStatus` | Real values, in `mongod`'s sections: `connections`, `opcounters`, `opLatencies`, `network`, `metrics`, `transactions`, `wiredTiger`, `globalLock`, `locks`, `mem` and others, plus a `secantus` section of the server's own. |
| `top` | Real per-namespace counts and times. |
| `dbStats`, `collStats` | Real counts and sizes, read from the WiredTiger tables. |
| `explain` | The plan `mongod` 8.2 reports; see [Indexes](indexes.md#explain). |

## Behaviour worth knowing

- **Sessions.** `startSession`, `endSessions`, `refreshSessions` and
  `killSessions` are real commands working on a real session table.
- **Transactions.** Multi-document transactions commit and abort as
  WiredTiger transactions. They need the default replica-set persona (not
  `--standalone`).
- **Idle cursors** time out after 10 minutes, as on `mongod`
  (`cursorTimeoutMillis`, default 600000).
- **TTL indexes** expire documents on a 60-second monitor pass, as on
  `mongod`; see [Indexes](indexes.md#ttl-indexes).
- **`_id` values** compare as BSON values do: `1`, `1.0` and
  `Decimal128("1")` are the same `_id`, so the second insert is a duplicate
  key error (11000).
- **BSON types are kept.** Documents are stored as the BSON the client sent,
  so an `Int64` reads back as an `Int64` and matches `$type: "long"`, not
  `"int"`.
- **`$lookup`** reads an index on the foreign field when there is one;
  `explain` then reports the `EQ_LOOKUP` stage with `strategy:
  "IndexedLoopJoin"`. `localField` / `foreignField` may be combined with a
  `pipeline`, as on `mongod`.
- **`$sample`** draws from fresh entropy on every call. Starting the server
  with the environment variable `SECANTUS_SAMPLE_SEED` set to an unsigned
  integer makes each `$sample` use that seed, so a program that needs a
  repeatable sample gets one.
- **`$median` and `$percentile`** use `mongod`'s `"approximate"` method (a
  t-digest), the only method `mongod` 8.2 accepts.
- **`$setWindowFields`** range windows take time units up to `week`, as on
  `mongod`. A `month`, `quarter` or `year` unit is refused, but with error 2
  and the generic message `aggregation pipeline uses a stage or operator not
  supported by the Rust server` where `mongod` names the unit.

## Security

SCRAM-SHA-256 and SCRAM-SHA-1 credentials are both created for every user by
default, as on `mongod` 8.2. `MONGODB-X509` authenticates a client by its
certificate over mutual TLS. Role-based access control, with built-in and
custom roles, is enforced when the server runs with `--auth`. TLS and mutual
TLS are configured in the `[tls]` section; see
[Authentication](authentication.md) and [Configuration](configuration.md).

## Maturity

SecantusDB is a beta. The driver test suites in the
[validation reports](validation-summary.md) and the differential tests against
`mongod` 8.2.11 are the evidence for the behaviour described here; there is no
claim of production-proven operation.
