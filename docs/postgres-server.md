# The PostgreSQL server

`secantusd-pg` (beta) is SecantusDB's PostgreSQL server: one self-contained
binary that speaks the PostgreSQL wire protocol on a TCP socket and stores
its data in WiredTiger. It is held to **PostgreSQL 15**: it reports
`server_version` 15.19, and a behaviour that differs from PostgreSQL 15's is
a bug. This page is the server's reference: its command line, databases,
logins, TLS, durability and embedding API. The SQL it runs is in the
[SQL / PostgreSQL interface](sql.md).

| | |
| --- | --- |
| Binary | `secantusd-pg` |
| Crate / library | [`secantus-pg`](https://crates.io/crates/secantus-pg), `secantus_pg::PgServer` |
| Default bind address | `127.0.0.1:25434` |
| Default data directory | `./secantus-pg-data` |
| Default login | user `postgres`, no password, database `postgres` |
| Ships for | Linux x86_64 and macOS arm64 (PyPI wheel, GitHub Releases); anywhere else, `cargo install` |
| Not available | a Windows release binary (the Windows wheel carries `secantusd-mdb` only); a Unix-domain socket |

## Command line

```text
secantusd-pg [<storage-path> [<host:port>]] [OPTIONS]
```

```bash
secantusd-pg                                    # ./secantus-pg-data on 127.0.0.1:25434
secantusd-pg ./pg-data 127.0.0.1:5432           # PostgreSQL's usual port
secantusd-pg ./pg-data 127.0.0.1:0              # a free port, printed on the ready line
secantusd-pg ./pg-data 127.0.0.1:5432 --database shop --database crm
```

| Argument | Meaning | Default |
| --- | --- | --- |
| `<storage-path>` | The data directory. Created if missing, reopened intact on later runs. | `./secantus-pg-data` |
| `<host:port>` | The address to listen on. Port `0` picks a free port. | `127.0.0.1:25434` |
| `--database NAME` | A database a client may connect to without `CREATE DATABASE` first. Repeatable. | none |
| `--trust-unknown-users` | Let a user name with no role in without a password. See [Users and passwords](#users-and-passwords). | off |
| `--tls-*`, `--hba-file`, `--ident-file` | See [TLS](#tls) and [A `pg_hba.conf`](#a-pg_hbaconf). | off |
| `-V`, `--version` | Print the version (and the source tree it was built from) and exit. | |
| `-h`, `--help` | Print the usage and exit. | |

Every option that takes a value accepts `--option value` and
`--option=value`. An option the server does not know is an error, and it
does not start. There is no configuration-file flag: settings come from a
`postgresql.conf` in the data directory and `ALTER SYSTEM`, as on PostgreSQL
(see [Settings](#settings)).

When it is ready to accept connections the server prints one line to
standard output:

```text
secantusd-pg listening on 127.0.0.1:5432 storage=./pg-data
```

The address on that line is the one it bound, so with port `0` this is where
the port is learned. A program that starts the server should wait for this
line and not probe the port.

| Signal | Effect |
| --- | --- |
| `SIGINT`, `SIGTERM` (Ctrl+C; Ctrl+Break on Windows) | Stops cleanly: the store is checkpointed and closed. |
| `SIGHUP` | Re-reads the TLS files, `pg_hba.conf` and `pg_ident.conf`. Never stops the server. |

## Databases

A new store has three databases, as a new PostgreSQL cluster does:
`postgres`, `template0` and `template1`. A connection to any other name is
refused with PostgreSQL's error:

```text
FATAL:  database "shop" does not exist     (SQLSTATE 3D000)
```

Make one with `CREATE DATABASE`, or name it when the server starts:

```bash
psql "postgresql://postgres@127.0.0.1:5432/postgres" -c "CREATE DATABASE shop"
# or
secantusd-pg ./pg-data 127.0.0.1:5432 --database shop
```

## Connecting

Any PostgreSQL client connects with an ordinary connection string. With the
server started as `secantusd-pg ./pg-data 127.0.0.1:5432`:

| Client | Connection |
| --- | --- |
| `psql` | `psql "postgresql://postgres@127.0.0.1:5432/postgres"` |
| psycopg 3 | `psycopg.connect("postgresql://postgres@127.0.0.1:5432/postgres")` |
| SQLAlchemy | `create_engine("postgresql+psycopg://postgres@127.0.0.1:5432/postgres")` |
| JDBC | `jdbc:postgresql://127.0.0.1:5432/postgres?user=postgres` |
| pgx (Go) | `postgres://postgres@127.0.0.1:5432/postgres` |
| libpq key/value | `host=127.0.0.1 port=5432 dbname=postgres user=postgres` |

```python
import psycopg

with psycopg.connect("postgresql://postgres@127.0.0.1:5432/postgres", autocommit=True) as conn:
    conn.execute("CREATE TABLE users (id int PRIMARY KEY, name text)")
    conn.execute("INSERT INTO users VALUES (1, 'Joe')")
    print(conn.execute("SELECT name FROM users WHERE id = 1").fetchone())  # ('Joe',)
```

The unmodified test suites of psycopg, SQLAlchemy, pgx and pgJDBC run
against the server weekly; their pass rates are in the validation reports
([psycopg](validation-report-psycopg-rust-server.md),
[SQLAlchemy](validation-report-sqlalchemy-rust-server.md),
[pgx](validation-report-pgx-rust-server.md),
[pgJDBC](validation-report-pgjdbc-rust-server.md)).

## Extensions

`CREATE EXTENSION` installs one of the extensions the server carries, and
`pg_available_extensions` lists them:

| Extension | Provides |
| --- | --- |
| `plpgsql` | PL/pgSQL (installed in every database, as on PostgreSQL) |
| `hstore` | the `hstore` type |
| `citext` | the case-insensitive `citext` type |
| `pgcrypto` | `digest`, `hmac`, `crypt`, `gen_salt` and the rest |
| `pg_trgm` | trigram similarity functions and operators |
| `btree_gin`, `btree_gist` | GIN and GiST operator classes over the scalar types |
| `postgis` | the `geometry` type |
| `vector` | pgvector's `vector` type, distances and exact search ([below](#vector-search)) |

Any other name is refused: `extension "ltree" is not available` (SQLSTATE
`0A000`).

### Vector search

`CREATE EXTENSION vector` installs [pgvector](https://github.com/pgvector/pgvector)
0.6.0's type: `vector(n)` columns up to 16,000 dimensions, the operators `<->`
(Euclidean distance), `<#>` (negative inner product), `<=>` (cosine distance),
`+`, `-` and `*`, the comparison operators and their `btree` operator class,
the casts to and from arrays, `avg` and `sum`, and the functions
`l2_distance`, `inner_product`, `cosine_distance`, `l1_distance`,
`vector_dims` and `vector_norm`. Text, binary and `COPY` formats are
pgvector's, so its client libraries work unchanged:

```python
import numpy as np
import psycopg
from pgvector.psycopg import register_vector

with psycopg.connect("postgresql://postgres@127.0.0.1:5432/postgres", autocommit=True) as conn:
    conn.execute("CREATE EXTENSION IF NOT EXISTS vector")
    register_vector(conn)
    conn.execute("CREATE TABLE items (id int PRIMARY KEY, embedding vector(3))")
    conn.execute("INSERT INTO items VALUES (1, %s), (2, %s)", (np.array([1, 2, 3]), np.array([4, 5, 6])))
    print(conn.execute("SELECT id FROM items ORDER BY embedding <-> %s LIMIT 1", (np.array([4, 4, 4]),)).fetchone())  # (2,)
```

Without an index a search reads every row and is exact. An `hnsw` index makes
it approximate and reads only the part of the graph it walks:

```sql
CREATE INDEX ON items USING hnsw (embedding vector_l2_ops) WITH (m = 16, ef_construction = 64);
SET hnsw.ef_search = 100;  -- 40 unless set; more finds more, and takes longer
SELECT id FROM items ORDER BY embedding <-> '[4,4,4]' LIMIT 10;
```

The operator classes are pgvector's: `vector_l2_ops` for `<->`, `vector_ip_ops`
for `<#>` and `vector_cosine_ops` for `<=>`, up to 2,000 dimensions. As in
pgvector:

- the planner uses the index for `ORDER BY column <operator> value` in
  ascending order, when it costs less than a scan and a sort; `EXPLAIN` shows
  which it chose;
- one search returns at most about `hnsw.ef_search` rows, and `WHERE`
  conditions are applied after it, so a selective one can return fewer rows
  than `LIMIT`. A partial index (`... WHERE category = 3`) has no such loss;
- `VACUUM` takes deleted rows out of the graph and mends it;
- a build holds its graph in `maintenance_work_mem`. A larger one goes on
  more slowly, with a `NOTICE` that says so: in a temporary file in the
  store's directory, about as large as the index.

An index is updated by the statements that write its table, and is right
after a rollback or a crash without being rebuilt. Opening a database reads
nothing of it. Searches keep the parts of the graphs they have read in memory
for the next ones, beside the WiredTiger cache: at most a quarter as much as
that cache may hold, and never more than 256 MB. What does not fit is read
through the cache, and the first searches after a start are slower than those
that follow.

`USING ivfflat` is not served yet: `CREATE INDEX` refuses it with SQLSTATE
`0A000`.

## When something is not supported

The server refuses what it does not implement, by name, with the SQLSTATE
PostgreSQL uses for an unsupported feature: **`0A000`
(`feature_not_supported`)**. It does not accept a statement and quietly do
something else. So a client or a coding assistant can tell an unsupported
feature from a mistake in the SQL: `0A000` means the SQL is valid
PostgreSQL that this server does not run yet; any other SQLSTATE is the one
PostgreSQL itself would give.

The known differences from PostgreSQL 15 are tracked, one item each with a
failing test, in
[`tasks/backlog-rust-postgres.md`](https://github.com/jdrumgoole/SecantusDB/blob/main/tasks/backlog-rust-postgres.md).

## Durability

An acknowledged `COMMIT` survives a crash or a power loss: the server syncs
its write-ahead log on every commit, PostgreSQL's default
(`synchronous_commit = on`). This differs from `secantusd-mdb`, whose default
is `mongod`'s (see [Configuration](configuration.md)).

| | |
| --- | --- |
| WiredTiger cache | 4 GB for the daemon (not configurable); 256 MB for an embedded `PgServer` unless set |
| Largest transaction | A transaction's uncommitted writes are held in the cache. With the daemon's 4 GB that is roughly a million small rows; a larger one is rolled back with an error. PostgreSQL has no such limit. |
| One server per directory | A second server on the same data directory, `secantusd-pg` or `secantusd-mdb`, exits: WiredTiger locks the directory. |

## Backup and restore

PostgreSQL's own tools work against the server: `pg_dump` (plain and
`-Fc` custom format), `pg_dumpall`, and `psql` to load a plain dump.

```bash
pg_dump    -h 127.0.0.1 -p 25434 -U postgres -d postgres -f backup.sql
pg_dumpall -h 127.0.0.1 -p 25434 -U postgres -f everything.sql

# Restore into another database (or another server):
psql -h 127.0.0.1 -p 25434 -U postgres -c 'CREATE DATABASE copy'
psql -h 127.0.0.1 -p 25434 -U postgres -d copy -v ON_ERROR_STOP=1 -f backup.sql
```

Measured with the PostgreSQL 15.20 client tools against `secantusd-pg`
0.1.0-beta.21: a table with a primary key, an index, array and `jsonb`
columns, and a view, dumped and restored into a second database.

There is no `pg_basebackup`, WAL archiving or point-in-time recovery: those
are PostgreSQL's replication protocol, which a single-node server does not
have. The MongoDB server's [backup archive and oplog replay](recovery.md)
do not apply to a `secantusd-pg` store.

## Settings

The server carries PostgreSQL 15's settings: `SHOW`, `SET`, `pg_settings`
and `current_setting()` work as they do there. A `postgresql.conf` in the
data directory is read at start, with what its `include`,
`include_if_exists` and `include_dir` lines name, below the
`postgresql.auto.conf` that `ALTER SYSTEM` writes. `pg_file_settings` lists
both, and `select pg_reload_conf()` puts a change in force.

## TLS

To offer TLS, give the server a PEM certificate chain and its private key:

```bash
secantusd-pg ./secantus-pg-data 127.0.0.1:5432 \
    --tls-cert-file server.crt --tls-key-file server.key
```

A client that asks for TLS then gets it (`sslmode=require`, `verify-ca`,
`verify-full`); one that does not ask is still served in the clear. Without
the pair the server answers a TLS request with "not supported", as PostgreSQL
does with `ssl = off`. These two options are in 0.1.0-beta.9 and later.

An encrypted key -- PKCS#8 (`-----BEGIN ENCRYPTED PRIVATE KEY-----`), or
OpenSSL's legacy form (`Proc-Type: 4,ENCRYPTED`, AES or DES-EDE3 in CBC
mode) -- needs `--tls-key-passphrase-command CMD`, PostgreSQL's
`ssl_passphrase_command`: the first line the shell command prints is the
passphrase, `%p` in it is the prompt and `%%` a `%`. It runs again on each
reload.

A password login over TLS is offered SCRAM channel binding
(`SCRAM-SHA-256-PLUS`), so a client with `channel_binding=require` connects.
Three more options stand in for a `pg_hba.conf`, for a server that has none.
Channel binding and these options are in 0.1.0-beta.10 and later.

| Option | What it does | PostgreSQL's equivalent |
| --- | --- | --- |
| `--tls-require` | Refuses a connection that is not TLS. | A `pg_hba.conf` with only `hostssl` lines |
| `--tls-ca-file ca.pem` | Asks a TLS client for a certificate. One it sends must be signed by a CA in this PEM file; a client that sends none still connects. | `ssl_ca_file` |
| `--tls-client-cert verify-ca` | A certificate must be sent. | `clientcert=verify-ca` |
| `--tls-client-cert verify-full` | A certificate must be sent and its common name must be the user name. A role with a password still gives it. | `clientcert=verify-full` |
| `--tls-client-cert cert` | The same check, and no password is asked for. | The `cert` method |

`--tls-client-cert` needs `--tls-ca-file`, and it refuses a connection that
is not TLS, as PostgreSQL allows `clientcert` on a `hostssl` line only.

```bash
secantusd-pg ./secantus-pg-data 127.0.0.1:5432 \
    --tls-cert-file server.crt --tls-key-file server.key \
    --tls-ca-file ca.pem --tls-client-cert verify-full
```

`pg_stat_ssl` has a row for each connection: whether it is TLS, the protocol
version, the cipher under OpenSSL's name, and the client certificate's
subject, serial number and issuer.

Four more, since 0.1.0-beta.12, say which certificates are accepted and
which roles they may log in as:

| Option | What it does | PostgreSQL's equivalent |
| --- | --- | --- |
| `--tls-crl-file crl.pem` | Refuses a client certificate that a revocation list in this PEM file names. | `ssl_crl_file` |
| `--tls-client-name DN` | Compares the certificate's whole subject with the user name, in place of its common name. With `verify-full` or `cert`. | `clientname=DN` |
| `--tls-ident-file pg_ident.conf` | A user name map file. With `--tls-user-map`. | `ident_file` |
| `--tls-user-map NAME` | Under `cert`, a certificate logs in as the roles the map `NAME` gives it, and only those. | `map=NAME` |

With a revocation list, every certificate in a client's chain needs a list
from its issuer that is in date, as OpenSSL requires of PostgreSQL: a
certificate whose CA has no list in the file, or only an expired one, is
refused. A list with no extensions, which `openssl ca -gencrl` writes by
default, is read. A list scoped by an issuing distribution point applies
only to the certificates it covers, and a delta list is read as a full one,
as OpenSSL applies them for PostgreSQL. A list with any other critical
extension stops the server from starting.

The subject under `--tls-client-name DN` is written as RFC 2253 has it, the
last attribute first: `CN=alice,O=Example`. That is seldom a user name, so
it goes with a map:

```
# pg_ident.conf: map name, what the certificate says, role
staff   "/^CN=(.*),O=Example$"   \1
staff   build-agent              ci
```

A line whose second field begins with `/` is a regular expression, and `\1`
in the role is what its first group matched. The expressions are the Rust
`regex` crate's, which agree with PostgreSQL's on what such a map is
written with; one that does not compile stops the server from starting.

The TLS files are read again on SIGHUP, and on `select pg_reload_conf()`
from a superuser: the certificate and key, the CA file, the revocation list
and the map. A connection made from then on gets what they hold. When they
cannot be used the server logs why and keeps what it had. SIGHUP never
stops the server: one with no TLS files and no `pg_hba.conf` logs that there
is nothing to reload and carries on. Windows has no SIGHUP; use
`select pg_reload_conf()` there.

A certificate whose signature is RSA-PSS is bound to with the hash its
parameters name. One signed with Ed25519 names no hash: channel binding is
offered, as PostgreSQL offers it, and a login that takes it up fails with
"could not find digest for NID UNDEF". libpq takes it up by default, so a
client of such a server needs `channel_binding=disable`.

## A `pg_hba.conf`

The options above apply one rule to every connection. `--hba-file` (since
0.1.0-beta.12) takes a `pg_hba.conf` in their place, and its lines decide
each login as PostgreSQL's do: the first line whose type, database, user
and address match the connection says how it must prove who it is, and a
connection no line matches is refused.

```
# TYPE     DATABASE  USER      ADDRESS        METHOD
host       all       postgres  127.0.0.1/32   trust
hostssl    appdb     +staff    10.0.0.0/8     scram-sha-256
hostssl    all       agent     all            cert map=agents
host       all       all       all            reject
```

```bash
secantusd-pg ./secantus-pg-data 0.0.0.0:5432 \
    --tls-cert-file server.crt --tls-key-file server.key --tls-ca-file ca.pem \
    --hba-file pg_hba.conf --ident-file pg_ident.conf
```

| Part of a line | What is read |
| --- | --- |
| Type | `host`, `hostssl`, `hostnossl`. A `local` line is read and never matches: there is no Unix-domain socket. |
| Database | `all`, `sameuser`, `samerole`, a name, or a list of these. |
| User | `all`, a name, `+role` for a role and its members, or a list. |
| Address | `all`, `samehost`, an address with a prefix length (`10.0.0.0/8`), or an address and a mask. |
| Method | `trust`, `reject`, `scram-sha-256`, `md5`, `password`, `cert`. |
| Options | `clientcert=verify-ca` or `verify-full`, `clientname=CN` or `DN`, and `map=` with `--ident-file`. |

With a file, a role that has no password cannot pass a `scram-sha-256` line,
and a user name with no role is refused, both as on PostgreSQL. The file is
read again on SIGHUP and on `select pg_reload_conf()`; one that cannot be
read leaves the old one in force.

Without `--hba-file`, a `pg_hba.conf` in the data directory (the store's
directory) is read in its place, with the `pg_ident.conf` beside it, as
PostgreSQL reads its default files; `SHOW hba_file` and `ident_file` name
them. A store with no such file is served by the options above.

The data directory's `postgresql.conf`, when it has one, is read too, with
what its `include`, `include_if_exists` and `include_dir` lines name, below
the `postgresql.auto.conf` that `ALTER SYSTEM` writes. `pg_file_settings`
lists both, and `select pg_reload_conf()` puts a change in force.

A line this server cannot apply stops it from starting, with the line's
number, so that no rule is silently skipped: a method that needs a service
outside the server (`peer`, `ident`, `gss`, `sspi`, `ldap`, `radius`, `pam`,
`bsd`). A host name for the address is matched by a reverse lookup of the
client's address confirmed forward, as PostgreSQL's is. `@file` inclusion reads a file of
names beside the `pg_hba.conf`, as PostgreSQL 15 does. `samehost`
and `samenet` match by this host's interface addresses and their networks,
as PostgreSQL's do.
`--hba-file` cannot be given with `--tls-require`, `--tls-client-cert`,
`--tls-client-name`, `--tls-user-map` or `--trust-unknown-users`: the file
says what those say.

## Users and passwords

A password file (`~/.pgpass`, or libpq's `passfile`) works as it does with
PostgreSQL. It is read by the client library, which sends the password it
finds there; the server sees an ordinary password login.

A user name there is no role for is refused, as PostgreSQL refuses a role
that does not exist: it is asked for a password, as PostgreSQL asks one
under a `scram-sha-256` line, and none it gives is right. Connect as
`postgres`, create the role first, or start the server with
`--trust-unknown-users` (`.trust_unknown_users(true)` on `PgBuilder`), which lets such a user in without a password. A role with no
password connects without one, so give `postgres` a password
(`ALTER ROLE postgres PASSWORD '...'`) and every login then needs one.
Until 0.1.0-beta.17 unknown users were trusted by default and
`--refuse-unknown-users` refused them; that flag is still accepted, and
changes nothing.

## Embedding in a Rust program

The `secantus-pg` crate is a library as well as a binary:
`secantus_pg::PgServer` runs the server inside your process, on a real TCP
port.

```toml
[dependencies]
# default-features = false leaves out the daemon binary and its allocator
secantus-pg = { version = "<version>", default-features = false }
```

```rust
let server = secantus_pg::PgServer::start()?;      // a temporary store, a free port
let (client, connection) =
    tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls).await?;
tokio::spawn(connection);
let one: i32 = client.query_one("SELECT 1", &[]).await?.get(0);
// dropping `server` stops it and removes the temporary store
```

| `PgServer` | |
| --- | --- |
| `PgServer::start()` | A server on a temporary store and a free port on `127.0.0.1`. |
| `PgServer::builder()` | A `PgBuilder`, for anything else. |
| `.dsn()` | The libpq key/value form: `host=127.0.0.1 port=<port> dbname=postgres user=postgres`. |
| `.url()` | The URL form: `postgresql://postgres@127.0.0.1:<port>/postgres`. |
| `.address()`, `.port()`, `.storage_path()` | Where it is listening and storing. |
| `.reload()` | Re-read the TLS and login files, as `SIGHUP` does. |
| `.stop()` | Stop it. Dropping the server does the same, and removes a temporary store. |
| `.close()` | Stop it, and answer whether the store closed cleanly. |

| `PgBuilder` method | Sets | Default |
| --- | --- | --- |
| `.storage_path(path)` | a data directory that is kept | a temporary one, removed on stop |
| `.host(host)`, `.port(port)` | the bind address | `127.0.0.1`, a free port |
| `.databases(["app"])` | databases that exist at start | none beyond `postgres` |
| `.cache_size("1G")` | the WiredTiger cache | `256M` |
| `.tls(cert, key)` | a PEM certificate and key | no TLS |
| `.tls_config(TlsConfig)` | client certificates, a revocation list, refusing non-TLS connections | |
| `.trust_unknown_users(true)` | let a user with no role in without a password | off |
| `.hba_file(path)`, `.ident_file(path)` | a `pg_hba.conf` and its `pg_ident.conf` | none |
| `.unix_listener(listener)` | a Unix socket the caller has bound, served instead of a TCP port | none |
| `.preallocate_log(false)` | log files only as long as what was written, so an existing store opens faster | preallocated |
| `.start()` | starts the server | |

`secantus_pg::prepare()` does the part of a start that depends on no store,
once per process, ahead of need: see [Starting a store when a client
arrives](embedded.md#starting-a-store-when-a-client-arrives).

The Python launcher's `PostgresServer.dsn` is the URL form (what
`PgServer::url()` returns), not the key/value form. From Python, see the
[Python launcher API](launcher-api.md).
