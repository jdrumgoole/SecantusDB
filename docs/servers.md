# The servers

SecantusDB is **two single-node database servers**, one per wire protocol,
both written in Rust over the same WiredTiger storage engine `mongod` ships.
You run one or both; each is its own process with its own data directory.

| | MongoDB server | PostgreSQL server (beta) |
| --- | --- | --- |
| Binary | `secantusd-mdb` | `secantusd-pg` |
| Crate | [`secantus-mdb`](https://crates.io/crates/secantus-mdb) | [`secantus-pg`](https://crates.io/crates/secantus-pg) |
| Library | `secantus_mdb::Server` | `secantus_pg::PgServer` |
| Wire protocol | MongoDB | PostgreSQL |
| Held to | `mongod` 8.2 | PostgreSQL 15 |
| Conformance | **99.5%** of pymongo's own suite | psycopg 3's own suite, unmodified |
| Speed | within 1.2×–3.6× of `mongod` per operation | see [Benchmark](benchmark.md) |
| Get it | PyPI, crates.io, GitHub Releases | PyPI, crates.io, GitHub Releases |

Each is held to the real product — **`mongod`** or **PostgreSQL** — never to
the other server. See [Installation](installation.md) for the three ways to
get them, and [Quickstart](quickstart.md) to run one.

Both store data on the vendored **WiredTiger** engine `mongod` ships, so the
on-disk durability story is the same. A table `secantusd-pg` creates reads back
through `secantusd-mdb` as a collection, with the `PRIMARY KEY` as `_id`; the
reverse does not work, and the two cannot serve the same directory at the same
time (WiredTiger's exclusive file lock makes the second server exit).

## Versioning

The servers are **separate deliverables on independent version lines**:

- **MongoDB server** — `0.5.3-beta.N` (SemVer pre-release), carried in lockstep
  across the MongoDB crates and surfaced over the wire as
  `buildInfo.secantusVersion` and by `secantusd-mdb --version`.
- **PostgreSQL server** — `0.1.0-beta.N`, on its own line
  (`secantusd-pg --version`).
- **The PyPI wheel** — versioned as the MongoDB server (`0.5.3-beta.199` is
  `0.5.3b199`); it bundles the newest released `secantusd-pg` alongside.

A change that touches only one server bumps only that server's version.

## Running each server

### MongoDB server

```bash
pip install SecantusDB      # prebuilt secantusd-mdb and secantusd-pg on PATH
# or: cargo install secantus-mdb --version 0.5.3-beta.200
secantusd-mdb --host 127.0.0.1 --port 27017 --storage-path ./secantus-data
```

From Rust, `secantus_mdb::Server` starts the same server in-process; from
Python, `secantusdb.MongoServer` does too (or as a child process, with
`embedded=False`). Standalone
`secantusd-mdb` archives are attached to the `secantusdb-v*` tags on
[GitHub Releases](https://github.com/jdrumgoole/SecantusDB/releases). The
daemon reads a `secantusd.toml` config (see [Configuration](configuration.md));
running it as a background service is in
[Running the MongoDB server](running.md), and how its releases are built is
in [MongoDB server releases](releases.md).

### PostgreSQL server

The PostgreSQL server is the `secantus-pg` crate on crates.io (`cargo
install secantus-pg --version 0.1.0-beta.22`), is in the PyPI wheel, and also ships as a standalone
`secantusd-pg` archive on
the `secantusd-pg-v*` tags on
[GitHub Releases](https://github.com/jdrumgoole/SecantusDB/releases):

```bash
pip install SecantusDB      # the same wheel carries secantusd-pg
secantusd-pg ./secantus-pg-data 127.0.0.1:5432
```

Its command line, databases, TLS, `pg_hba.conf`, durability and embedding API
are in [The PostgreSQL server](postgres-server.md); the SQL it runs is in the
[SQL / PostgreSQL interface](sql.md).

## What each server does **not** support

Both servers are single-node by design: nothing that needs a second node is
implemented (replica sets of more than one member, sharding and elections on
the MongoDB side; streaming replication and hot standby on the PostgreSQL
side). A feature a server does not implement is refused by name, with the
error the real product gives for it, never accepted and ignored.

### Rust MongoDB server

The Rust MongoDB server passes 99.5% of pymongo's suite. The remaining *feature* differences (full matrix in the
[Feature comparison](feature-comparison.md)) are:

- **Text search** — text indexes (error 67) and `$text` (error 27).
- **Server-side JavaScript** — `$where`, `$function`, `$accumulator` and
  `mapReduce` with JavaScript functions; the server answers as
  `mongod --noscripting` does (error 31264).
- **Atlas features** — `$search`, `$vectorSearch` and search indexes (error
  31082, as a self-managed `mongod`).
- **Authentication** beyond SCRAM-SHA-256, SCRAM-SHA-1 and `MONGODB-X509`
  (no LDAP, Kerberos, AWS or OIDC).
- **Point-in-time restore over the wire** — there is no wire command; restore
  with the `secantusd-mdb restore` CLI subcommand.
- **Known differences from `mongod`** — each one is an item, with a test
  that fails while it is open, in
  [`tasks/backlog-rust-mongodb.md`](https://github.com/jdrumgoole/SecantusDB/blob/main/tasks/backlog-rust-mongodb.md).

The current Rust-server pass rate, and the exact set of failing pymongo tests,
is regenerated each run into the
[Rust-server validation report](validation-report-rust-server.md). Every
supported command, operator, stage and index type is listed in the
[MongoDB server reference](mongodb-reference.md).

### Rust PostgreSQL server

`secantusd-pg` refuses what it does not implement with SQLSTATE `0A000`
(`feature_not_supported`), naming the feature. Extensions other than
`plpgsql`, `hstore`, `citext`, `pgcrypto`, `pg_trgm`, `btree_gin`,
`btree_gist` and `postgis` are not available. What it runs is in the
[SQL / PostgreSQL interface](sql.md); what is still open is in
[`tasks/backlog-rust-postgres.md`](https://github.com/jdrumgoole/SecantusDB/blob/main/tasks/backlog-rust-postgres.md).
