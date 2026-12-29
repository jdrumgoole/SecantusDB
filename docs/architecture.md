# Architecture

SecantusDB is two servers, `secantusd-mdb` (MongoDB wire protocol) and
`secantusd-pg` (PostgreSQL wire protocol), built from one Cargo workspace
under `crates/`. Each is layered outermost-in: a TCP accept loop (with TLS) on
a wire-protocol codec, on a command layer, on pure operator engines, on a
WiredTiger-backed storage layer. The wire layer never knows about commands,
the command layer never knows about SQL, and the pure engines take documents
in and out with no I/O.

## The MongoDB server

| Crate | Layer |
| --- | --- |
| `secantus-wire` | MongoDB wire framing: message header, `OP_MSG` (2013) and legacy `OP_QUERY` / `OP_REPLY` for the handshake. |
| `secantus-server` | The TCP accept loop and connection handling over `secantus-wire` and `secantus-commands`, with TLS (rustls), command-line and config parsing, and the service installer. |
| `secantus-commands` | Command dispatch: the dispatch table, the error contract (`{ok: 0, errmsg, code, codeName}`, `CommandNotFound` for an unknown command), cursors, and the command handlers, including the planner and `explain`. |
| `secantus-admin` | The admin console, `secantus-mdb-admin`: a program of its own with its HTTP listener, token gate, page templates and static files. It is a client of the server over the wire protocol, as a driver is, and no part of the server; it links no storage. |
| `secantus-auth` | SCRAM-SHA-256 (and SCRAM-SHA-1) mechanics, X509 name matching and role resolution. |
| `secantus-core` | The pure operator engines: query matcher, update operators, projection, the aggregation pipeline and expression evaluator, sort keys, geo and collation. No I/O, no WiredTiger. |
| `secantus-vector` | Vector distances (AVX2, AVX-512 and NEON, chosen at run time) and the HNSW graph algorithms, as pgvector defines them. No I/O, no WiredTiger: `secantus-storage` keeps the graphs. |
| `secantus-icu` | The ICU collator `mongod` links (ICU 57.1), so collation compares as `mongod` does. |
| `secantus-storage` / `secantus-storage-adapter` | The WiredTiger-backed `Storage` (collections, documents, indexes, oplog and pre-image tables, transactions, backup and point-in-time recovery) and its adapter to the command layer. |
| `secantus-wt` / `secantus-wiredtiger-sys` | Safe Rust bindings over the vendored WiredTiger C library (bindgen over its headers), and the build of WiredTiger itself (static, from `vendor/wiredtiger`). |
| `secantusdb` | The `secantusd-mdb` binary and the `secantus-mdb` library (`secantus_mdb::Server`). |
| `secantus-core-py`, `secantus-server-py`, `secantus-storage-py` | Thin PyO3 binding crates (`_secantus_core`, `_secantus_server`, `_secantus_storage`). `_secantus_server` is the extension behind the PyPI wheel's in-process `MongoServer` ([Python launcher API](launcher-api.md)); the other two are used by the repository's own tests in a source build. Python is never in the request path. |

`secantus-wire`, `secantus-commands`, `secantus-server`, `secantus-admin`,
`secantus-auth` and `secantus-core` do not link WiredTiger, so they build and test on their own;
the crates that do link it are built from their own directories (CMake
builds the vendored WiredTiger).

The engines are checked against `mongod` directly. Where an exact
reproduction is not achievable, an engine **defers**: it rejects the
construct with a clean error rather than return a subtly different answer.

## The PostgreSQL server

| Crate | Layer |
| --- | --- |
| `secantus-pgwire` | SecantusDB's fork of `pgwire`: the PostgreSQL v3 wire protocol as a library. |
| `secantus-pg-query` | SecantusDB's fork of `pg_query`: PostgreSQL's own parser (libpg_query). |
| `secantus-pgplan` | Plans PostgreSQL parse trees, including the filters its scans pass to `secantus-core`'s matcher. |
| `secantus-pgcatalog` | The SQL catalog documents (`pg_catalog` and friends). |
| `secantus-pg` | The server: executor, catalogs, roles and authentication, TLS, and the `secantusd-pg` binary and `secantus_pg::PgServer` library. |

The PostgreSQL server shares the storage layer with the MongoDB server. From
`secantus-core` it borrows only the filter matcher and BSON ordering, and from
`secantus-vector` the vector distances and graphs; its expression evaluation, joins, aggregates and functions are its own.

## Storage

Both servers share one storage format on WiredTiger, the same engine `mongod`
ships, laid out as `mongod` 8.2 lays it out (store format 16):

- **`_mdb_catalog` lists every collection and index with its ident.** Each
  collection is a table of its own, keyed by RecordId (so walking it gives
  insertion order), and each index is a table of its own, keyed by `mongod`'s
  KeyString. Dropping or renaming a collection changes the catalog only.
- **Documents are opaque BSON blobs.** Filtering, projection, sorting and
  updates happen in the engines after decoding; the storage layer never
  inspects a document. Any lossy intermediate form (JSON, native column
  types) would show a client the difference for `ObjectId`, `Decimal128`,
  int32 versus int64, dates, `Binary` and regexes.
- **Index keys are KeyStrings**, whose byte order matches BSON's cross-type
  sort order, so numbers of different types that compare equal collide and
  order correctly.
- **The oplog is `local.oplog.rs`, beside a pre-image table.** They back
  change streams and point-in-time recovery. Sizes are kept in `sizeStorer`
  and the write-ahead log is in `journal/`, with `storage.bson` naming the
  engine, as in a `mongod` data directory.
- **A SQL row's tuple header is beside its document.** PostgreSQL's `xmin`,
  `cmin`, `xmax` and `ctid` are in `secantus_pg_tuple_headers`, keyed by the
  collection's ident and the RecordId and written in the document's
  transaction, so `mongod` and `secantusd-mdb` read the columns alone. A
  row `secantusd-mdb` writes loses its header.

`mongod` 8.2 opens a store `secantusd-mdb` wrote, and `secantusd-mdb` opens a
store `mongod` wrote (refusing by name what it cannot serve), as a hand-off
and never at the same time. A store in an older SecantusDB layout is refused by
name, with dump-and-restore advice.

A data directory written by `secantusd-pg` opens in `secantusd-mdb` (a table
reads back as a collection, with the `PRIMARY KEY` as `_id`), but not at the
same time: WiredTiger's exclusive file lock makes the second server exit. The
reverse direction does not work, because `secantusd-pg` resolves names through
a catalog that only `CREATE TABLE` writes.

## Concurrency

Each accepted connection is served on its own thread over WiredTiger
sessions, so reads proceed in parallel and write throughput is
bounded by WiredTiger's own write path and the durability setting
(`--sync-on-commit`, the logged or non-logged data tables). See
[Concurrency](concurrency.md) for what scales and what does not, and
[Benchmark](benchmark.md) for measured numbers against `mongod`.

Tests of the servers run against real on-disk WiredTiger, never a mock.
