# SecantusDB

:::{warning}
**Beta software.**

SecantusDB is a beta. Its interfaces (command-line flags, the `secantusdb`
launcher, the Rust crates' public API) may still change before 1.0. **The
on-disk format is `mongod` 8.2's own**, on the WiredTiger engine MongoDB
ships: `mongod` 8.2 opens a store `secantusd-mdb` wrote, and `secantusd-mdb`
opens one `mongod` wrote. It has not been proven in production: keep backups,
and run a real `mongod` or `postgres` where you need a production track
record.
:::

**A single-node MongoDB and PostgreSQL database, written in Rust.**
SecantusDB is two real database servers over the same
[WiredTiger](https://github.com/wiredtiger/wiredtiger) storage engine
`mongod` ships:

- **`secantusd-mdb`** speaks the MongoDB wire protocol and behaves as
  `mongod` 8.2, so any MongoDB driver or tool
  ([`pymongo`](https://pymongo.readthedocs.io/en/stable/),
  [`mongo-go-driver`](https://github.com/mongodb/mongo-go-driver),
  `mongosh`, `mongodump` / `mongorestore`) connects unchanged.
- **`secantusd-pg`** (beta) speaks the PostgreSQL wire protocol and behaves
  as PostgreSQL 15, so `psql`, `psycopg`, SQLAlchemy, `pg_dump` and other
  PostgreSQL clients connect unchanged.

Each is one self-contained binary. Run it as a daemon, in a container, or
start it from your own program; within single-node scope the client cannot
tell it from the real product: same handshake, same wire frames, same error
codes.

## Get it

Three ways (see [Installation](installation.md)):

- **PyPI** — `pip install SecantusDB` puts both prebuilt binaries on
  `PATH` and adds the `secantusdb` Python launcher (Linux x86_64, macOS
  arm64).
- **crates.io** — `cargo install secantus-mdb --version 0.5.3-beta.200` and
  `cargo install secantus-pg --version 0.1.0-beta.21` build each server from
  source; each crate is also a Rust library (`secantus_mdb::Server`,
  `secantus_pg::PgServer`).
- **GitHub Releases** — prebuilt archives of each server.

## Run it

```bash
secantusd-mdb --host 127.0.0.1 --port 27017 --storage-path ./secantus-data
secantusd-pg ./secantus-pg-data 127.0.0.1:5432
```

```bash
mongosh mongodb://127.0.0.1:27017
psql "host=127.0.0.1 port=5432 dbname=postgres user=postgres"
```

Or start one from your own code, on a free port with a temporary data
directory:

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as server:
    client = MongoClient(server.uri)
    db = client["mydb"]
    db["users"].insert_one({"_id": 1, "name": "Joe"})
    assert db["users"].find_one({"_id": 1})["name"] == "Joe"
```

```python
import psycopg
from secantusdb import PostgresServer

with PostgresServer() as server, psycopg.connect(server.dsn, autocommit=True) as conn:
    conn.execute("CREATE TABLE users (id int PRIMARY KEY, name text)")
    conn.execute("INSERT INTO users VALUES (1, 'Joe')")
    assert conn.execute("SELECT name FROM users WHERE id = 1").fetchone() == ("Joe",)
```

## What's in scope

**MongoDB server.** What a single-node application uses, behaving as `mongod`
8.2 does: CRUD and bulk writes, cursors, aggregation pipelines with the
expression language, multi-document transactions and retryable writes,
change streams (collection, database and cluster scope; resume tokens;
pre- and post-images), indexes (single-field, compound, multikey, unique,
sparse, partial, TTL, hashed, wildcard, geospatial) with `mongod`'s query
planner and `explain` output, views, capped, clustered and time-series
collections, schema validation, SCRAM and X.509 authentication with enforced
role-based access control, TLS, and backup with point-in-time recovery. The
complete lists are in the [MongoDB server reference](mongodb-reference.md).

**PostgreSQL server.** The wire protocol real clients use (the simple and
extended query protocols, prepared statements and portals, text and binary
formats, `COPY`, server-side cursors, `LISTEN` / `NOTIFY`), SQL parsed with
PostgreSQL's own grammar, transactions with savepoints, the catalogs clients
introspect, SCRAM logins, `pg_hba.conf` and TLS. See
[The PostgreSQL server](postgres-server.md) and the
[SQL / PostgreSQL interface](sql.md).

The conformance evidence is the official drivers' own test suites, run
unmodified against the servers: see the
[validation summary](validation-summary.md) and its per-driver reports.

## What's out of scope

Anything that needs more than one node: replica sets of more than one
member, sharding and elections on the MongoDB side; streaming replication
and hot standby on the PostgreSQL side.

Not implemented on the MongoDB server: text indexes and `$text`, server-side
JavaScript (`$where`, `$function`, `$accumulator`, JS `mapReduce`), Atlas
Search, and authentication mechanisms beyond SCRAM and MONGODB-X509 (LDAP,
Kerberos, MONGODB-AWS, MONGODB-OIDC).

A feature a server does not implement is refused with the error the real
product gives, never accepted and ignored. [The servers](servers.md) says
what each one does not support.

## Quick links

Start:

- [Installation](installation.md) — PyPI, crates.io and prebuilt binaries.
- [Quickstart](quickstart.md) — run either server as a daemon or start it
  from your own code.
- [Examples](examples.md) — `pymongo` and `psycopg` examples that run as
  written.
- [The servers](servers.md) — the two servers, their versions and what each
  doesn't support yet.
- [For AI assistants](ai.md) — the facts a coding assistant needs, on one
  page, and [`llms.txt`](https://secantusdb.com/docs/llms.txt).

Reference:

- [Configuration](configuration.md) — every `secantusd-mdb` flag, config
  key, environment variable and exit code.
- [MongoDB server reference](mongodb-reference.md) — every supported
  command, operator, stage and index type, and how an unsupported one
  answers.
- [The PostgreSQL server](postgres-server.md) — `secantusd-pg`'s command
  line, databases, logins, TLS, durability, backups and embedding API.
- [SQL / PostgreSQL interface](sql.md) — the SQL `secantusd-pg` runs.
- [Python launcher API](launcher-api.md) — `MongoServer` / `PostgresServer`
  from `pip install SecantusDB`.
- [Embedded in your application](embedded.md) — `secantus_mdb::Server` and
  its `Builder`, for running the MongoDB server inside a Rust program.

MongoDB server topics:

- [Running the MongoDB server](running.md) — running it as a background
  service, the slow-operation log, the `--standalone` persona.
- [Indexes](indexes.md) — index types, the planner, hints, `explain`.
- [Aggregation](aggregation.md) — how pipelines behave.
- [Geospatial](geospatial.md) — `2d` and `2dsphere` indexes,
  `$geoWithin` / `$geoIntersects` / `$near` / `$nearSphere`, `$geoNear`.
- [Change streams](change-streams.md) — `watch()`, resume tokens,
  pre-images, retention.
- [Authentication](authentication.md) — SCRAM, X.509, users and roles.
- [Backup & point-in-time recovery](recovery.md) — backup archives, oplog
  replay to a timestamp, oplog archiving.
- [Running in production](production.md) — a single-node deployment:
  `systemd`, TLS, backups, monitoring.
- [Concurrency](concurrency.md) — what scales with clients and what
  doesn't.
- [Compatibility](compatibility.md) — known differences from `mongod`.
- [Feature comparison](feature-comparison.md) — MongoDB against the server,
  feature by feature.

Project:

- [Architecture](architecture.md) — the layers and the on-disk format.
- [Benchmarks](benchmark.md), [conformance](conformance.md) with its
  [validation summary](validation-summary.md), and
  [test coverage](coverage.md).
- [MongoDB server releases](releases.md) — how a release is built, the
  version scheme and the platforms.
- [Admin console](admin.md) — `secantus-mdb-admin`, the web console for a
  running `secantusd-mdb`: a program of its own, started with the server's
  address.

## License

SecantusDB is dual-licensed:

- **Code** — GPL-2.0-only. SecantusDB bundles the
  [WiredTiger](https://github.com/wiredtiger/wiredtiger) storage engine,
  which is itself GPL-2/GPL-3, so the combined work is GPL.
- **Written content** — [Creative Commons Attribution 4.0
  International](https://creativecommons.org/licenses/by/4.0/) (CC-BY
  4.0). Covers this documentation, the project README, the validation
  reports, and `pymongo_validation/README.md`. Reuse and adapt freely
  with attribution.

```{toctree}
:maxdepth: 2
:caption: Contents
:hidden:

installation
quickstart
examples
servers
launcher-api
embedded
configuration
running
cloud
mongodb-reference
postgres-server
ai
architecture
indexes
geospatial
aggregation
sql
change-streams
authentication
admin
opsboard
recovery
production
concurrency
compatibility
feature-comparison
benchmark
conformance
coverage
validation-summary
validation-report-rust-server
validation-report-pymongo-async-rust-server
validation-report-go-rust-server
validation-report-node-rust-server
validation-report-java-rust-server
validation-report-kotlin-rust-server
validation-report-ruby-rust-server
validation-report-rust-rust-server
validation-report-php-lib-rust-server
validation-report-php-ext-rust-server
validation-report-c-rust-server
validation-report-cxx-rust-server
validation-report-dotnet-rust-server
validation-report-psycopg-rust-server
validation-report-slt-rust-server
validation-report-sqlalchemy-rust-server
validation-report-pgx-rust-server
validation-report-sqlstress-rust-server
validation-report-pgtest-rust-server
validation-report-pgjdbc-rust-server
releases
changelog
```
