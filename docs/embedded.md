# Embedded in your application

The MongoDB server can run inside the program that uses it, from Rust or
from Python.

## From Rust

The `secantus-mdb` crate starts the server **in-process**: a real server on a
real TCP port, with a temporary store removed on drop, so any number of servers
can run in parallel. Add it as a dependency and connect the official
`mongodb` driver:

```rust
let server = secantus_mdb::Server::start()?;   // temporary store, OS-assigned port
let client = mongodb::sync::Client::with_uri_str(server.uri())?;
client.database("mydb").collection("users")
    .insert_one(mongodb::bson::doc! {"_id": 1, "name": "Joe"})?;
```

`Server::builder()` sets a persistent store, a port, auth
([Authentication](authentication.md)), TLS ([Configuration](configuration.md#tls)),
the WiredTiger cache and the background sweepers. Like the daemon, it expires TTL-indexed
documents every 60 seconds. To get an expiry sooner, set
`ttlMonitorSleepSecs` with `setParameter`, as on `mongod`, and wait for `serverStatus().metrics.ttl.passes` to move instead of sleeping. A
server started this way advertises a
single-node replica set named `secantus` and enables test commands.

### `Server` and `Builder`

`Server::start()` is `Server::builder().start()`. Every `Builder` setting:

| Method | Default | Sets |
| --- | --- | --- |
| `storage_path(path)` | a temporary directory, removed when the server is dropped | Keep the store at `path` (created if missing) and leave it there. |
| `host(host)` | `"127.0.0.1"` | The interface to bind. |
| `port(port)` | `0`, an OS-assigned free port | The port to bind. |
| `replica_set(Some(name))` / `replica_set(None)` | `Some("secantus")` | The replica-set name to advertise, or a plain standalone. Change streams and transactions need a replica set. |
| `auth(bool)` | `false` | Require authentication. |
| `tls(TlsOptions)` | none | Serve TLS. |
| `cache_size(size)` | `"256M"` | The WiredTiger cache cap (`"256M"`, `"1G"`). The daemon's default is larger, `mongod`'s. |
| `test_commands(bool)` | `true` | Accept test-only commands such as `configureFailPoint`. The daemon's default is off. |
| `ttl_sweep(Some(duration))` / `ttl_sweep(None)` | 60 seconds | How often TTL-indexed documents are expired; `None` starts the monitor switched off. |
| `noop_heartbeat(Some(duration))` | `None` | Write a no-op oplog entry this often, which keeps a quiet change stream's resume token advancing. |
| `unix_listener(listener)` | none | Serve this Unix socket, which the caller has bound, instead of a TCP port. |
| `preallocate_log(bool)` | `true` | Reserve each log file to its full 128 MB. Off, an existing store opens several times faster and a journaled write costs somewhat more. |
| `start()` | | Open the store and start serving: `Result<Server, Error>`. |

A running `Server` has `uri()` (`mongodb://host:port/?directConnection=true`),
`address()`, `port()`, `storage_path()` and `stop()`. Dropping it stops the
server and, for a temporary store, removes the directory. `close()` stops it
too, and answers whether the store closed cleanly.

### Starting a store when a client arrives

A program that keeps many stores and runs only the ones in use can have
processes ready before it knows which store each will serve:

```rust
// Once per process: everything a start does that depends on no store.
secantus_mdb::prepare()?;

// The client may connect to this socket already; it waits.
let listener = std::os::unix::net::UnixListener::bind("/run/app/db.sock")?;

// Later, when there is a store to serve:
let server = secantus_mdb::Server::builder()
    .storage_path("/data/customer-42")
    .preallocate_log(false)
    .unix_listener(listener)
    .start()?;
// ...
server.close()?; // every acknowledged write is in the store's files
```

`secantus_pg` has the same `prepare()`, `unix_listener`, `preallocate_log` and
`close()`. In either crate, `cargo run --release --example wake` times a start,
the first reply and a close on a store of yours.

## From Python

`pip install SecantusDB` provides the `secantusdb` package, whose
`MongoServer` runs the MongoDB server **inside your Python process**, the way
SQLite does, on a free port and with a temporary data directory unless you
pass `storage_path`:

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as server:
    client = MongoClient(server.uri)
    client["mydb"]["users"].insert_one({"_id": 1, "name": "Joe"})
```

Its arguments, members and errors, what running in-process changes (one
process's fate, `fork()`, several servers, the Python versions it needs) and
`MongoServer(embedded=False)`, which runs the bundled binary as a child
process, are in the [Python launcher API](launcher-api.md).

## The `RustServer` handle (source builds)

`MongoServer` drives `RustServer`, the extension's lifecycle handle, which a
checkout built with the storage-engine flag
(`SKBUILD_CMAKE_DEFINE=SECANTUS_BUILD_STORAGE_ENGINE=ON uv sync --extra dev`)
exposes as the top-level `_secantus_server` module. The project's own tests
and gauges use it directly. The accept loop runs on a GIL-released native
thread, and Python holds only a thin lifecycle handle:

```python
import _secantus_server
from pymongo import MongoClient

srv = _secantus_server.RustServer("./secantus-data", 0)  # storage_path, port
host, port = srv.address
client = MongoClient(host, port, directConnection=True)
client["mydb"]["users"].insert_one({"_id": 1, "name": "Joe"})
srv.stop()
```

Python is only the launcher — every byte of the request path (wire parse,
dispatch, operators, storage) is Rust. `pymongo` connects over real TCP
exactly as it would to the daemon.

### Constructor

```python
RustServer(
    storage_path,                  # WiredTiger home; created if absent
    port=0,                        # 0 = OS-assigned
    host="127.0.0.1",
    replica_set_name=None,         # None = plain standalone hello; pass
                                   # "secantus" to advertise the single-node
                                   # replica-set persona (change streams
                                   # need it)
    enable_oplog=True,             # oplog + change streams
    require_auth=False,            # SCRAM required on every command
    tls_cert_file=None,            # server TLS (pair with tls_key_file)
    tls_key_file=None,
    tls_ca_file=None,              # mTLS client-cert verification
    tls_require_client_cert=False,
    cache_size="4G",               # WiredTiger cache cap (filled lazily)
    session_max=1000,              # WiredTiger session cap
    sync_on_commit=False,          # fsync every commit (j:true semantics)
    oplog_nonlogged=None,          # oplog tables log=(enabled=false)
    data_nonlogged=None,           # WAL-log only the oplog; data tables
                                   # recover by replay from the last
                                   # stable checkpoint (mongod's split;
                                   # the default, see below)
    checkpoint_seconds=None,       # stable-checkpoint cadence (default 60)
    ttl_sweep_seconds=None,        # TTL monitor cadence; None = switched
                                   # off until setParameter turns it on
    noop_heartbeat_seconds=None,   # noop oplog heartbeat; None = none
    enable_test_commands=True,     # configureFailPoint & co.; mongod's
                                   # default (and MongoServer's) is False
)
```

The storage-mode kwargs default to `None` = defer to the matching
`SECANTUS_*` env var (`SECANTUS_OPLOG_NONLOGGED`,
`SECANTUS_CHECKPOINT_SECONDS`), so env-driven workflows are unchanged; an
explicit value wins over the environment for this server only. The
exception is `data_nonlogged`, which is on unless set to `False`, as
`secantusd-mdb` creates its stores: data tables that are not logged keep the
history a snapshot read at a past time (`readConcern: {level: "snapshot",
atClusterTime: ...}`) reads, which WiredTiger keeps for no logged table. A
store created with `data_nonlogged=False` refuses such a read (246).
Every write's oplog entry is written inside the write's own transaction, as
mongod writes it (the asynchronous oplog drainer was removed, 2026-11-20). A
store whose data tables are not logged (the default) refuses
`oplog_nonlogged=True`, because its data is
recovered by replaying the logged oplog; with the oplog out of the log too,
a crash would lose every write since the last checkpoint (RM-731). A
non-logged oplog needs `data_nonlogged=False`. The table-config modes (`oplog_nonlogged`,
`data_nonlogged`) are create-time-sticky: they shape fresh stores, and an
existing store keeps the mode it was created with (`data_nonlogged` is
recorded in the store and always wins on reopen).

A new store is initiated as mongod initiates a one-member replica set: the
oplog (held to its size in bytes, 192 MB on macOS and otherwise 5% of the
free disk; `replSetResizeOplog` changes it) begins with the `initiating set`
no-op, the `local.replset.*` and `local.system.rollback.id` collections are
written, and a checkpoint makes the oplog's catalog entry durable before any
write is accepted. Crash recovery replays the oplog from WiredTiger's
recovery timestamp, the stable timestamp of the last checkpoint, as
mongod's does.

Properties and methods: `srv.address` → `(host, port)` tuple, `srv.version`
→ the embedded crate version (also surfaced over the wire as
`buildInfo.secantusVersion`), `srv.stop()` → drain connections and close
storage, raising `RuntimeError` if WiredTiger's final checkpoint fails. The module attribute `_secantus_server.__version__` carries the
same version string.

### Tests under pytest-xdist

`port=0` plus a unique `storage_path`
per test (pytest's `tmp_path` gives both isolation and cleanup):

```python
import pytest

@pytest.fixture
def rust_server(tmp_path):
    import _secantus_server
    srv = _secantus_server.RustServer(str(tmp_path), 0)
    try:
        yield srv
    finally:
        srv.stop()
```

## The PostgreSQL server

`secantus_pg::PgServer` embeds the PostgreSQL server in a Rust program: see
[The PostgreSQL server](postgres-server.md#embedding-in-a-rust-program). From
Python, `secantusdb.PostgresServer` runs it as a child process
([Python launcher API](launcher-api.md)).
