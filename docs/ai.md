# For AI assistants

The facts a coding assistant (or a developer in a hurry) needs to use
SecantusDB correctly, on one page. Every statement here is repeated, with
detail, on the page it links to. A plain-text index of the documentation for
tools is at [`llms.txt`](https://secantusdb.com/docs/llms.txt).

## What it is

SecantusDB is two single-node database servers written in Rust, over the
WiredTiger storage engine:

| | MongoDB server | PostgreSQL server (beta) |
| --- | --- | --- |
| Binary | `secantusd-mdb` | `secantusd-pg` |
| Speaks | the MongoDB wire protocol | the PostgreSQL wire protocol |
| Behaves as | `mongod` 8.2 (reports `8.2.11`) | PostgreSQL 15 (reports `15.19`) |
| Clients | any MongoDB driver, `mongosh`, `mongodump` | any PostgreSQL driver, `psql`, `pg_dump` |
| Rust crate | `secantus-mdb` (`secantus_mdb::Server`) | `secantus-pg` (`secantus_pg::PgServer`) |
| Python (`pip install SecantusDB`) | `secantusdb.MongoServer`, in-process | `secantusdb.PostgresServer`, a child process |
| Default address | `127.0.0.1:27017` | `127.0.0.1:25434` |
| Default data directory | `./secantus-data` | `./secantus-pg-data` |
| Reference | [Configuration](configuration.md), [MongoDB server reference](mongodb-reference.md) | [The PostgreSQL server](postgres-server.md), [SQL](sql.md) |

Use the driver, queries and error handling you would use with `mongod` or
PostgreSQL. Only the connection string changes.

## Rules that prevent the common mistakes

1. **It is single-node.** There is no replication, sharding or failover, and
   nothing that needs a second node. The MongoDB server answers `hello` as
   the primary of a one-member replica set named `secantus`, so change
   streams, transactions and retryable writes work with an ordinary
   connection string.
2. **An unsupported feature is an error, never a silent no-op.** The MongoDB
   server answers with `mongod`'s error for an unknown name or a missing
   component (see [the table](mongodb-reference.md#how-an-unsupported-feature-answers));
   the PostgreSQL server answers with SQLSTATE `0A000`. Do not write code
   that assumes a refused feature was accepted.
3. **Not supported on the MongoDB server:** server-side JavaScript
   (`$where`, `$function`, `$accumulator`, JS `mapReduce`); Atlas Search
   (`$search`; `$text` and `$vectorSearch` work); LDAP, Kerberos, AWS and OIDC
   authentication.
4. **PostgreSQL extensions available:** `plpgsql`, `hstore`, `citext`,
   `pgcrypto`, `pg_trgm`, `btree_gin`, `btree_gist`, `postgis`. Any other
   `CREATE EXTENSION` fails with `0A000`.
5. **One server per data directory at a time.** A second server on a
   directory that is open exits. The two servers cannot serve one directory
   together.
6. **PostgreSQL logins:** the user is `postgres`, with no password, and the
   databases are `postgres`, `template0` and `template1`. An unknown
   database is refused (`3D000`): run `CREATE DATABASE`, or start the server
   with `--database NAME`. An unknown user is refused.
7. **Authentication is off by default on both servers,** and both listen on
   loopback only. Turn on `--auth` (MongoDB) or set a password and a
   `pg_hba.conf` (PostgreSQL) before binding to another interface.
8. **The Python package is `secantusdb`** (`from secantusdb import
   MongoServer, PostgresServer`). `import secantus` and `SecantusDBServer`
   belong to deprecated Python servers that are not on PyPI.
9. **`cargo install` needs `--version`**, because both crates are
   pre-releases: see [Installation](installation.md).

## Start a server

From a shell:

```bash
secantusd-mdb --port 27017 --storage-path ./secantus-data
secantusd-pg ./secantus-pg-data 127.0.0.1:5432
```

Each prints one line on standard output when it is accepting connections:
`secantusd-mdb listening on <host:port>` and
`secantusd-pg listening on <host:port> storage=<directory>`. With port `0`
the system picks a free port and that line is how to learn it. Both stop
cleanly on SIGINT or SIGTERM.

From Python (a free port and a temporary directory, removed on exit):

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as server:
    db = MongoClient(server.uri)["app"]
    db["users"].insert_one({"_id": 1, "name": "Joe"})
```

```python
import psycopg
from secantusdb import PostgresServer

with PostgresServer() as server, psycopg.connect(server.dsn, autocommit=True) as conn:
    conn.execute("CREATE TABLE users (id int PRIMARY KEY, name text)")
```

`MongoServer(storage_path="dir", port=27017)` and
`PostgresServer(storage_path="dir", port=5432)` keep the data. The full
signatures are in the [Python launcher API](launcher-api.md).

From Rust:

```rust
let server = secantus_mdb::Server::start()?;   // server.uri()
let pg = secantus_pg::PgServer::start()?;      // pg.url() or pg.dsn()
```

## Connection strings

| Server | Connection string |
| --- | --- |
| MongoDB | `mongodb://127.0.0.1:27017/` |
| MongoDB with `--auth` | `mongodb://user:password@127.0.0.1:27017/?authSource=admin` |
| MongoDB with TLS | `mongodb://host:27017/?tls=true&tlsCAFile=ca.pem` |
| PostgreSQL | `postgresql://postgres@127.0.0.1:5432/postgres` |
| PostgreSQL, libpq keywords | `host=127.0.0.1 port=5432 dbname=postgres user=postgres` |

## Where to look

| Question | Page |
| --- | --- |
| Is this MongoDB command, operator, stage or index type supported? | [MongoDB server reference](mongodb-reference.md) |
| Is this SQL statement, type or function supported? | [SQL / PostgreSQL interface](sql.md) |
| What flags and config keys does `secantusd-mdb` take? | [Configuration](configuration.md) |
| What flags does `secantusd-pg` take; how do logins, TLS and backups work? | [The PostgreSQL server](postgres-server.md) |
| How do I start a server from Python? | [Python launcher API](launcher-api.md) |
| How do users, roles and X.509 work on the MongoDB server? | [Authentication](authentication.md) |
| How do I back up and restore? | [Backup and recovery](recovery.md) (MongoDB), [Backup and restore](postgres-server.md#backup-and-restore) (PostgreSQL) |
| How do change streams behave? | [Change streams](change-streams.md) |
| What does `explain` report, and which index is used? | [Indexes](indexes.md) |
| What is known to differ from `mongod` or PostgreSQL today? | [`tasks/backlog-rust-mongodb.md`](https://github.com/jdrumgoole/SecantusDB/blob/main/tasks/backlog-rust-mongodb.md), [`tasks/backlog-rust-postgres.md`](https://github.com/jdrumgoole/SecantusDB/blob/main/tasks/backlog-rust-postgres.md) |
