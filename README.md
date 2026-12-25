<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/jdrumgoole/SecantusDB/main/brandkit/wordmark-horizontal-on-dark.svg">
    <img src="https://raw.githubusercontent.com/jdrumgoole/SecantusDB/main/brandkit/wordmark-horizontal.svg" alt="SecantusDB — the SQLite of document databases" width="460">
  </picture>
</p>

[![Status: beta](https://img.shields.io/badge/status-beta-yellow)](#beta-software)
[![License: GPL-2.0-only (code) + CC-BY-4.0 (content)](https://img.shields.io/badge/license-GPL--2.0--only%20%2B%20CC--BY--4.0-blue)](#license)
[![Python: 3.10+](https://img.shields.io/badge/python-3.10%2B-blue)](https://www.python.org/)
[![Documentation](https://img.shields.io/badge/docs-secantusdb.com-3b82f6)](https://secantusdb.com/docs/index.html)

> [!WARNING]
> **Beta software.** <a id="beta-software"></a>
>
> SecantusDB is a beta. Its command-line flags and public APIs may still
> change before 1.0. **The on-disk format is `mongod` 8.2's own**, on the
> WiredTiger engine MongoDB ships: `mongod` 8.2 opens a store
> `secantusd-mdb` wrote, and `secantusd-mdb` opens one `mongod` wrote. A
> store in an older SecantusDB layout is refused by name, with
> dump-and-restore advice. It has not been proven in production: keep
> backups, and run a real `mongod` or `postgres` where you need a
> production track record.

**A single-node MongoDB and PostgreSQL database.** SecantusDB speaks
the real **MongoDB** and **PostgreSQL** wire protocols on a real TCP
socket, over the same **WiredTiger** storage engine MongoDB ships. Point
your existing driver at it — `pymongo`, `mongo-go-driver`, `mongosh`,
`psycopg`, `psql`, SQLAlchemy — and your application code doesn't know
the difference, as long as it only needs single-node behaviour. No
`mongod` or `postgres` to install, one self-contained binary, run as a
standalone daemon or started from your own code.

Three ways to get it.

**From PyPI**, with both Rust servers prebuilt (Linux x86_64 and macOS
arm64), started from your own code in two lines:

```bash
pip install SecantusDB
```

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as server:  # a free port and a temporary data directory
    client = MongoClient(server.uri)
    db = client["mydb"]
    db["users"].insert_one({"_id": 1, "name": "Joe"})
    assert db["users"].find_one({"_id": 1})["name"] == "Joe"
```

```python
import psycopg
from secantusdb import PostgresServer  # the PostgreSQL server is beta

with PostgresServer() as server:
    with psycopg.connect(server.dsn, autocommit=True) as conn:
        conn.execute("CREATE TABLE users (id int PRIMARY KEY, name text)")
        conn.execute("INSERT INTO users VALUES (1, 'Joe')")
        assert conn.execute("SELECT name FROM users WHERE id = 1").fetchone() == ("Joe",)
```

The wheel also puts `secantusd-mdb` and `secantusd-pg` on your `PATH`.

**From crates.io**, built from source with a Rust toolchain:

```bash
cargo install secantus-mdb --version 0.5.3-beta.200   # MongoDB: the `secantusd-mdb` daemon
cargo install secantus-pg --version 0.1.0-beta.21      # PostgreSQL: the `secantusd-pg` daemon
secantusd-mdb --port 27017 --storage-path ./secantus-data
```

Both crates are pre-releases, so `cargo install` needs the `--version`:
without it cargo stops at "nothing to install". The current versions are on
the [`secantus-mdb`](https://crates.io/crates/secantus-mdb) and
[`secantus-pg`](https://crates.io/crates/secantus-pg) pages. Each crate is
also a library: `secantus_mdb::Server` and `secantus_pg::PgServer` start a
server inside a Rust program.

**As standalone archives** of both servers, attached to their tags on
[GitHub Releases](https://github.com/jdrumgoole/SecantusDB/releases).

Single-node only by design: replica sets, sharding, streaming
replication, and anything else that depends on real cluster topology are
out of scope. Within that scope, SecantusDB is the database your driver
thinks it's talking to — same handshake, same wire frames, same error
codes.

## The two servers

Two wire protocols, one storage format.

| Server | Wire | Run it as | |
| --- | --- | --- | --- |
| **MongoDB server** | MongoDB | `secantusd-mdb` / `secantus_mdb::Server` / Python `MongoServer` | The [`secantus-mdb`](https://crates.io/crates/secantus-mdb) crate; prebuilt binaries per platform; in the PyPI wheel |
| **PostgreSQL server** (beta) | PostgreSQL | `secantusd-pg` / `secantus_pg::PgServer` / Python `PostgresServer` | The [`secantus-pg`](https://crates.io/crates/secantus-pg) crate; prebuilt binaries on [GitHub Releases](https://github.com/jdrumgoole/SecantusDB/releases); in the PyPI wheel |

Both are written in Rust. Each is held to the **real product**: `mongod` 8.2
for the MongoDB server, PostgreSQL 15 for the PostgreSQL server. See
[The servers](https://secantusdb.com/docs/servers.html) for what each one
does not support yet.

The earlier Python servers (`src/secantus/`) are deprecated: they are not
published, not tested in CI, and get no new work.

**Sharing one store.** The two servers write one on-disk format, and can
**hand a directory over**, never serve it at the same time: WiredTiger takes
an exclusive file lock, so a second server pointed at a directory that is
already open exits. The hand-over works in one direction: a table written by
`secantusd-pg` reads back through `secantusd-mdb` as a collection, with its
`PRIMARY KEY` as `_id`. A collection written through the MongoDB server is
not visible to the PostgreSQL server.

## Storage engine

SecantusDB uses **the same WiredTiger C library mongod ships** —
vendored at `vendor/wiredtiger/` (mongodb-8.2.11, WiredTiger 12.0) and built from source
into the wheel. There is no re-implementation of the storage engine:
B-trees, page eviction, write-ahead logging, durability, and on-disk
format are all WiredTiger's.

The layers above storage — command dispatch, query planning, the
operator engines — are where the servers differ. On a like-for-like
benchmark, with both servers as a single-node replica set, the **Rust
MongoDB server runs within 1.2×–3.6× of `mongod`** per operation (reads
at the low end, `delete_many` and aggregation at the high end). See
[`docs/benchmark.md`](https://secantusdb.com/docs/benchmark.html) for
the numbers and methodology. The right use is single-node
applications, development, containers, and services where conformance
and WiredTiger durability matter more than per-operation latency.

## What's in scope: MongoDB

Everything a single-node application needs from the wire — the
handshake (`hello` / `isMaster` / `ping` / `buildInfo` / ...), CRUD
(`insert` / `find` / `update` / `delete` / `findAndModify` / `count` /
`drop`), cursors with `getMore` / `killCursors`, aggregation pipelines
and the expression language they need, multi-document transactions, and
**change streams** (single-node, oplog-backed; collection / db / cluster
scope; resume tokens; `fullDocument: "updateLookup"`; pre-images via
`fullDocumentBeforeChange`; blocking `awaitData` getMore). All backed by
a real query planner with **index acceleration** — single-field,
compound, mixed-direction, multikey, unique, partial, sparse, TTL, hashed,
wildcard, sort —
`explain` output (`IXSCAN` vs `COLLSCAN`), and geo support
(`$geoWithin` / `$geoIntersects` / `$near` / `$nearSphere`, `$geoNear`,
`2dsphere` and `2d` indexes).

The target is **mongod 8.x**, and the Rust server passes **99.5%** of
pymongo's own unmodified test suite (1,205 of 1,210 run, 2026-09-28).
Twelve other official drivers run their suites against it too — see the
[conformance validation summary](https://secantusdb.com/docs/validation-summary.html).

**Security**: SCRAM-SHA-256 and SCRAM-SHA-1 authentication, the **MONGODB-X509**
cert-as-username mechanism, native **TLS / mTLS**, and role-based
**authorization** with mongod's built-in roles. All off by default; turn
auth on with `--auth`, provision users with
`createUser`, then connect with the standard
`MongoClient(uri, username=, password=)` shape. See
[Authentication](https://secantusdb.com/docs/authentication.html).

What's **not supported:** replica sets of more than one member and
sharding (out of scope by design), auth mechanisms beyond SCRAM /
MONGODB-X509 (no LDAP / Kerberos / AWS / OIDC), text indexes and `$text`,
Atlas Search, and server-side JavaScript (`$where` / `$function` /
`$accumulator` / JS `mapReduce`). Each is refused with the error `mongod`
gives; none is silently ignored. The complete list of supported commands,
operators and stages is the
[MongoDB server reference](https://secantusdb.com/docs/mongodb-reference.html).

## What's in scope: PostgreSQL

The subset of the PostgreSQL wire protocol real clients use — the
extended query protocol (Parse / Bind / Describe / Execute), prepared
statements and portals, text *and* binary formats, transactions with
savepoints and two-phase commit, `COPY`, server-side cursors,
`LISTEN` / `NOTIFY`, and the catalog tables a client introspects.

The **Rust PostgreSQL server** parses SQL with `libpg_query` — the real
PostgreSQL grammar. Of the 5,731 tests of psycopg 3's own unmodified
suite that ran against it on 2026-10-10 (macOS, psycopg 3.3.4), it passes
**5,544 and fails none**; psycopg skips 149 and expects 34 to fail. That
gauge measures the protocol and the type system. The query language now
covers joins, correlated subqueries and CTEs, window functions, `GROUP BY`
with `GROUPING SETS`, views, indexes, `ALTER TABLE`, `ON CONFLICT`,
`MERGE`, triggers and PL/pgSQL functions, and it offers TLS
(`--tls-cert-file` / `--tls-key-file`), with client certificates and SCRAM
channel binding since 0.1.0-beta.10. Not yet: a collection written through
the MongoDB server read as a table. What it does not do it refuses
with SQLSTATE `0A000` rather than answering wrongly.

See [The PostgreSQL server](https://secantusdb.com/docs/postgres-server.html)
for the command line, logins, TLS and backups, and
[SQL / PostgreSQL interface](https://secantusdb.com/docs/sql.html) for the
SQL it runs.

## Installation

```bash
pip install SecantusDB
```

The wheel carries the two Rust servers as prebuilt binaries, `secantusd-mdb`
(MongoDB) and `secantusd-pg` (PostgreSQL, beta), plus the `secantusdb`
Python launcher. It needs Python 3.10 or newer and is published for:

- Linux x86_64 (glibc; the tag names the minimum glibc version)
- macOS arm64 (Apple Silicon)
- Windows x86_64, from the first release after 2026-12-15 (`secantusd-mdb`
  only until a `secantusd-pg` release newer than 0.1.0-beta.21, the first
  with a Windows build, is the one the wheel bundles)

On any other platform,
install from crates.io: `cargo install secantus-mdb --version 0.5.3-beta.200`
and `cargo install secantus-pg --version 0.1.0-beta.21`. Each needs a Rust
toolchain and builds WiredTiger as part of the crate. Standalone archives of
`secantusd-mdb` (Linux x86_64, macOS arm64, Windows x86_64) and `secantusd-pg`
(Linux x86_64, macOS arm64, and Windows x86_64 from the release after
0.1.0-beta.21) are attached to the `secantusdb-v*` and
`secantusd-pg-v*` tags on
[GitHub Releases](https://github.com/jdrumgoole/SecantusDB/releases).

See [Installation](https://secantusdb.com/docs/installation.html) for dev-install instructions.

## Standalone daemons (drop-in `mongod` / `postgres` replacements)

Installing the wheel (`pip install SecantusDB`) or the `secantus-mdb` crate
puts `secantusd-mdb` on your `PATH` (or unpack a release archive). Run it like you'd run `mongod`:

```bash
secantusd-mdb --host 127.0.0.1 --port 27017 --storage-path ./secantus-data
```

The Rust PostgreSQL server comes from the same wheel, the `secantus-pg` crate
or a release archive, and takes positional arguments:

```bash
secantusd-pg ./secantus-pg-data 127.0.0.1:5432
```

Then point any driver or tool at it — **no application code changes**,
just the connection string:

```bash
mongosh mongodb://127.0.0.1:27017
mongodump --uri mongodb://127.0.0.1:27017 --out ./dump
psql "host=127.0.0.1 port=5432 dbname=postgres user=postgres"
```

## Examples

A walk through the operations a typical application exercises — connect,
insert, index, query, drop. Full version with explanations: [examples in
the docs](https://secantusdb.com/docs/examples.html).

```python
from pymongo import MongoClient
from secantusdb import MongoServer

# A free port and a temporary data directory; pass storage_path= to keep
# the data across restarts.
with MongoServer() as server:
    client = MongoClient(server.uri)
    cellar = client["wine_cellar"]
    bottles = cellar["bottles"]

    # --- Insert ---
    bottles.insert_one(
        {"_id": 1, "name": "Pommard 2018", "region": "Burgundy", "year": 2018}
    )
    bottles.insert_many(
        [
            {"_id": 2, "name": "Brunello 2015", "region": "Tuscany", "year": 2015},
            {"_id": 3, "name": "Barolo 2017", "region": "Piedmont", "year": 2017},
            {"_id": 4, "name": "Pommard 2020", "region": "Burgundy", "year": 2020},
        ]
    )

    # --- Indexes ---
    bottles.create_index([("year", 1)])                     # single-field
    bottles.create_index([("region", 1), ("year", -1)])     # compound

    # --- Query ---
    drinkable_now = list(
        bottles.find({"year": {"$lte": 2018}}).sort("year")
    )
    assert [b["name"] for b in drinkable_now] == [
        "Brunello 2015",
        "Barolo 2017",
        "Pommard 2018",
    ]

    by_region = list(
        bottles.aggregate(
            [
                {"$group": {"_id": "$region", "count": {"$sum": 1}}},
                {"$sort": {"_id": 1}},
            ]
        )
    )

    # --- Drop ---
    bottles.drop()                              # one collection
    client.drop_database("wine_cellar")         # whole database
```

## Admin console

`secantus-mdb-admin` is a web console for a running `secantusd-mdb`: browse
collections, watch live metrics, tail change streams, inspect query plans,
manage users and take backups. It is a program of its own that connects to
the server as a driver does, and it ships beside the server in the release
archives and the PyPI package:

```bash
secantusd-mdb --port 27018 --storage-path ./data
secantus-mdb-admin mongodb://127.0.0.1:27018
# admin console on http://127.0.0.1:53212/?t=TOKEN     <- open this
```

<img src="https://raw.githubusercontent.com/jdrumgoole/SecantusDB/main/docs/screenshots/admin-dashboard.png" alt="The SecantusDB admin dashboard: live server metrics, operation counters and per-second charts." width="900">

It binds `127.0.0.1` and is plain HTTP, guarded by a token made anew at
each start; on a server started with `--auth` it also asks for a database
login, and each page runs as that user. See
[the admin console docs](https://secantusdb.com/docs/admin.html) for its
pages, its limits and its security notes.

## Documentation

Full docs are at [secantusdb.com/docs](https://secantusdb.com/docs/index.html).
Highlights:

- [Quickstart](https://secantusdb.com/docs/quickstart.html) — running a server, and starting one from your own code.
- [The servers](https://secantusdb.com/docs/servers.html) — the two servers, and what each doesn't support yet.
- [Configuration](https://secantusdb.com/docs/configuration.html) — every `secantusd-mdb` flag and config key.
- [MongoDB server reference](https://secantusdb.com/docs/mongodb-reference.html) — every supported command, operator, stage and index type.
- [The PostgreSQL server](https://secantusdb.com/docs/postgres-server.html) — `secantusd-pg`'s command line, logins, TLS and backups.
- [SQL / PostgreSQL interface](https://secantusdb.com/docs/sql.html) — the supported SQL surface.
- [For AI assistants](https://secantusdb.com/docs/ai.html) — the facts a coding assistant needs, on one page ([`llms.txt`](https://secantusdb.com/docs/llms.txt)).
- [Architecture](https://secantusdb.com/docs/architecture.html) — the layered design.
- [Indexes](https://secantusdb.com/docs/indexes.html) — what `find()` and `aggregate` accelerate,
  `explain` semantics, hints, partial indexes, TTL.
- [Aggregation](https://secantusdb.com/docs/aggregation.html) — supported pipeline stages and
  expression operators.
- [Compatibility](https://secantusdb.com/docs/compatibility.html) — the divergences you should know
  about before you point an application at SecantusDB.
- [Conformance validation](https://secantusdb.com/docs/validation-summary.html) — each
  official driver's own test suite run **unmodified** against SecantusDB,
  with a cross-driver summary table and a per-driver report. The
  other-language gauges catch wire-protocol bugs that pymongo's
  permissive client accepts silently (e.g. int32-vs-int64 cursor ids).

## Development

```bash
git clone https://github.com/jdrumgoole/SecantusDB.git
cd SecantusDB
git submodule update --init vendor/wiredtiger
./inv sync                     # uv sync --all-extras, rebuilding the Rust core
./inv rust-binary-build        # secantusd-mdb (debug)
./inv rust-pgserver-build      # secantusd-pg (debug)
./inv rust-gate                # fmt, clippy and tests for the Rust crates
```

Common workflows:

```bash
uv run python -m invoke fmt    # ruff format
uv run python -m invoke lint   # ruff check
uv run python -m invoke test   # pytest, parallel
uv run python -m invoke docs   # build Sphinx docs (warnings as errors)
```

## License

SecantusDB is dual-licensed:

- **Code** — GPL-2.0-only. See [`LICENSE`](https://github.com/jdrumgoole/SecantusDB/blob/main/LICENSE). SecantusDB bundles
  the [WiredTiger](https://github.com/wiredtiger/wiredtiger) storage
  engine (itself GPL-2/GPL-3), so the combined work is GPL.
- **Written content** — [Creative Commons Attribution 4.0
  International (CC-BY 4.0)](https://creativecommons.org/licenses/by/4.0/).
  See [`LICENSE-DOCS`](https://github.com/jdrumgoole/SecantusDB/blob/main/LICENSE-DOCS). Covers `README.md`, everything
  under `docs/`, the validation reports, and `pymongo_validation/README.md`.
  Operational instructions to AI assistants (`CLAUDE.md`) and vendored
  third-party content (under `vendor/`) are out of scope.
