# Python launcher API

`pip install SecantusDB` installs the `secantusdb` package. It is the only
Python API the wheel provides; the servers themselves are Rust.

```python
from secantusdb import (
    MongoServer,        # the MongoDB server, in-process by default
    PostgresServer,     # the PostgreSQL server, a child process
    ServerStartError,   # a server did not start
    ForkedServerError,  # an in-process MongoServer used from a forked child
    binary_path,        # where a bundled binary is
)
```

| Class | Server | Runs as | Connection string |
| --- | --- | --- | --- |
| `MongoServer` | `secantusd-mdb` | threads inside your Python process (default), or a child process with `embedded=False` | `server.uri` |
| `PostgresServer` | `secantusd-pg` (beta) | a child process | `server.dsn` |

Both serve a real TCP port on `127.0.0.1`; a driver connects as it would to
`mongod` or `postgres`.

## Signatures

```python
MongoServer(storage_path=None, *, port=0, startup_timeout=60.0, embedded=True,
            admin=False, admin_port=None)
PostgresServer(storage_path=None, *, port=0, startup_timeout=60.0)
```

| Argument | Meaning |
| --- | --- |
| `storage_path` | The data directory, created if absent and kept after `stop()`. With `None`, a temporary directory is used and removed on `stop()`. |
| `port` | TCP port; `0` (the default) picks a free one. Read the port in use from `server.port`. |
| `startup_timeout` | Seconds to wait for a child process to report that it is listening. Not used by an in-process `MongoServer`, whose start is a library call. |
| `embedded` (`MongoServer` only) | `True` (the default) runs the server inside this process. `False` runs the bundled `secantusd-mdb` binary as a child process. |
| `admin` (`MongoServer` only) | `True` also serves the server's [admin console](admin.md) on a free port of `127.0.0.1`, in either mode. `False` (the default) serves none. |
| `admin_port` (`MongoServer` only) | The console's port; `0` picks a free one. Giving a port turns the console on by itself. A port that cannot be had makes `start()` raise `ServerStartError`. |

## Members

Both classes are context managers (`with MongoServer() as server:`), which
call `start()` on entry and `stop()` on exit.

| Member | Meaning |
| --- | --- |
| `start()` | Start the server and return it once it is listening. Raises `ServerStartError` if it cannot start, and `RuntimeError` if it is already started. |
| `stop()` | Stop the server and remove a temporary store. See [Stopping](#stopping). |
| `host`, `port` | The address the server is listening on, set by `start()`. `host` is always `127.0.0.1`. |
| `storage_path` | The data directory in use, a `pathlib.Path`. |
| `output` | A child process's most recent output lines (up to 200), for diagnosing a failure. Always `""` for an in-process `MongoServer`, which writes to your process's stderr. |
| `embedded` (`MongoServer`) | Whether this server runs in-process. |
| `uri` (`MongoServer`) | `mongodb://127.0.0.1:<port>/`, for `pymongo` or any MongoDB driver. |
| `admin_url` (`MongoServer`) | `http://127.0.0.1:<port>/?t=<token>`, the address that opens the admin console, or `None` when none is served. It carries the console's token: treat it as a password. |
| `admin_address` (`MongoServer`) | The console's `(host, port)`, or `None`. |
| `admin_token` (`MongoServer`) | The console's token, or `None`: what a script sends as the `X-Admin-Token` header. It is never in `repr(server)`, and `output` holds the binary's `admin console on` line with the token replaced by `<token>`. |
| `dsn` (`PostgresServer`) | `postgresql://postgres@127.0.0.1:<port>/postgres`, for `psycopg` or any PostgreSQL driver. |

```python
import psycopg
from pymongo import MongoClient
from secantusdb import MongoServer, PostgresServer

with MongoServer() as mongo:
    MongoClient(mongo.uri)["mydb"]["users"].insert_one({"_id": 1, "name": "Joe"})

with PostgresServer() as pg, psycopg.connect(pg.dsn, autocommit=True) as conn:
    conn.execute("CREATE TABLE users (id int PRIMARY KEY, name text)")
```

## What the servers are started with

The launcher sets the storage path and the port, and nothing else is
configurable through it.

| | `MongoServer` | `PostgresServer` |
| --- | --- | --- |
| Bind address | `127.0.0.1` | `127.0.0.1` |
| Authentication | off | user `postgres`, no password; a user name with no role is refused |
| TLS | off | off |
| Databases | any (created on first write) | `postgres`, `template0`, `template1`; make more with `CREATE DATABASE` |
| Topology | a single-node replica set named `secantus`, so change streams and transactions work | single node |
| Other | test commands off; TTL documents expire every 60 seconds | |

An in-process `MongoServer` and a child-process one behave the same.

For authentication, TLS, another bind address or any other option, run the
daemon yourself. `binary_path` gives the bundled binary, and each daemon
prints one line when it is ready:

```python
import subprocess
from secantusdb import binary_path

proc = subprocess.Popen(
    [str(binary_path("secantusd-mdb")), "--port", "27017",
     "--storage-path", "./secantus-data", "--auth"],
    stdout=subprocess.PIPE, text=True,
)
for line in proc.stdout:               # "secantusd-mdb listening on 127.0.0.1:27017"
    if "listening on" in line:
        break
```

The flags are in [Configuration](configuration.md) for `secantusd-mdb` and
[The PostgreSQL server](postgres-server.md) for `secantusd-pg`. Keep reading
`proc.stdout` (or send it to a file) for as long as the server runs: a pipe
nobody reads fills, and the server then blocks.

## In-process `MongoServer`

"In-process" means no child process, not no socket: the server's threads
serve a loopback TCP port, and Python is never in the request path: it
starts and stops the server, and the driver connects to `server.uri` as it
would to `mongod`. Start-up is a library call, with no process to spawn and
no banner to wait for. From a Rust program, the same server is
`secantus_mdb::Server`: see [Embedded in your application](embedded.md).

- **One process's fate.** A crash in the server (a WiredTiger panic, an
  abort) ends your Python process too, where a child process would have died
  alone. That is what a database inside your process means (SQLite's model
  too). Pass `embedded=False` when you need the isolation.
- **Fork.** The server's threads do not survive `fork()`. A forked child can
  still connect to the parent's server through `server.uri`, and leaving the
  parent's `with` block in the child does nothing, but `start()` or `stop()`
  in the child raises `ForkedServerError`. Use the `spawn` start method for
  `multiprocessing` (the default on macOS), or start the server after
  forking.
- **Several servers** can run in one process on different `storage_path`s,
  each with its own WiredTiger connection. Two on the same path are refused by WiredTiger's lock, as two daemons are.
- **Python versions.** The in-process server needs CPython 3.10 or later with
  the stable ABI. On a Python without it, chiefly free-threaded CPython
  (3.13t, 3.14t), pip installs a wheel without the extension, and there
  `MongoServer()` raises `ServerStartError` naming
  `embedded=False`, which works. It never falls back to a child process on
  its own.

## Stopping

| Server | `stop()` does |
| --- | --- |
| In-process `MongoServer` | Closes the store (WiredTiger's final checkpoint). If that fails it raises `RuntimeError` and keeps the directory, temporary or not: the store is the evidence. |
| Child process (`MongoServer(embedded=False)`, `PostgresServer`) | Asks the server to shut down (`SIGTERM`; Ctrl+Break on Windows), waits up to 30 seconds, then kills it. |

Either way a temporary store is removed afterwards, and a `storage_path` you
passed is kept.

## Errors

| Exception | Raised when |
| --- | --- |
| `ServerStartError` | The server did not start: a port in use, a store locked by another server, a child process that exited or stayed silent past `startup_timeout`, or no in-process extension for this Python. For a child process the message carries the server's output. |
| `ForkedServerError` | `start()` or `stop()` on an in-process `MongoServer` in a forked child of the process that started it. |
| `RuntimeError` | `start()` on a server already started, or an in-process `stop()` whose final checkpoint failed. |
| `FileNotFoundError` | The install has no binary for this platform. A Windows install has no `secantusd-pg`, so `PostgresServer().start()` raises this there. |

## `binary_path(name)`

Returns the `pathlib.Path` of a bundled binary, `"secantusd-mdb"` or
`"secantusd-pg"`. Raises `ValueError` for another name and
`FileNotFoundError` if the install has no such binary for the platform.

The wheel also puts `secantusd-mdb` and `secantusd-pg` on `PATH` as console
commands that run those binaries.
