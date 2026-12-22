# Admin console

`secantus-mdb-admin` is the admin console for the MongoDB server: a set of
web pages for browsing and administering a running `secantusd-mdb`. It is
a program of its own. It connects to the server as a driver does, over the
MongoDB wire protocol, and serves its pages on a port of its own; the
server has no console inside it and no option for one.

It ships beside the server: in the release archives, in the `SecantusDB`
package on PyPI (as the `secantus-mdb-admin` command), and on crates.io
as the `secantus-admin` crate. It needs nothing of the server's but its
address, so it can run on the server's machine or on another. The pages
load nothing from the network: the scripts, the stylesheet and the charts
are compiled into the binary.

One console administers one server: the one it was started for. There is
no "connect to another server" page. The PostgreSQL server,
`secantusd-pg`, has no console yet.

## Start it

Start the server, then the console, giving it the server's address:

```bash
secantusd-mdb --port 27018 --storage-path ./data
secantus-mdb-admin mongodb://127.0.0.1:27018
```

The console prints the address that opens it:

```text
admin console on http://127.0.0.1:53212/?t=TOKEN
```

Open that address in a browser. Ctrl-C (or `SIGTERM`) stops the console;
the server is not affected.

```text
secantus-mdb-admin [OPTIONS] [URI]
```

| Argument or option | Default | Meaning |
|---|---|---|
| `URI` | `mongodb://127.0.0.1:27017` | The server to administer: `mongodb://host[:port]`, or a bare `host[:port]`. |
| `--port PORT` | `0` | The port the console listens on. `0` takes a free one. |
| `--bind ADDR` | `127.0.0.1` | The address the console listens on. |
| `--state-dir DIR` | your own data directory | Where the query page's history is kept. See [Query](#query-query). |
| `--no-history` | | Keep no query history. |
| `--log-level LEVEL` | `WARNING` | `DEBUG`, `INFO`, `WARNING` or `ERROR`, to standard error. |
| `--help`, `--version` | | Print the usage, or the version. |

The server must be running when the console starts: a console that cannot
reach it exits with `no connection to the server at HOST:PORT: ...`. A port
the console cannot have is a failure to start too
(`failed to start the admin console on ADDR:PORT: ...`). Either way the
exit status is 1; a mistyped option exits with 2.

If the server stops while the console runs, the console goes on running.
Its pages show that the server cannot be reached, `/healthz` reports
`"mongo_ok": false`, and the pages answer again once a server is back at
that address. What the console read at its start (the server's version,
whether it asks for a login) is not read again: restart the console after
changing the server's `--auth` setting or upgrading it.

### The connection string

The console connects to exactly one server, directly.

| Part | Meaning |
|---|---|
| `host[:port]` | The server. The port defaults to 27017. An IPv6 address goes in brackets: `mongodb://[::1]:27018`. |
| `tls=true` | Connect with TLS, to a server started with [TLS](configuration.md). |
| `tlsCAFile=PATH` | The certificate authority that signed the server's certificate, as PEM. Needed with `tls=true` unless `tlsAllowInvalidCertificates=true`. |
| `tlsCertificateKeyFile=PATH` | The console's own certificate and key, as PEM in one file, for a server that asks its clients for one. |
| `tlsAllowInvalidCertificates=true` | Accept any certificate. The connection is encrypted and the server is not identified. |
| `tlsAllowInvalidHostnames=true` | Accept a certificate issued for another host name. |
| `tlsInsecure=true` | Both of the two above. |
| `directConnection=true` | Accepted, and what the console does anyway. |

Anything else is refused by name rather than ignored:

- **A user name or password.** On a server with access control you log in
  on the console's page (below). A password on a command line is visible
  in the machine's process list.
- **A list of hosts, `mongodb+srv://`, `replicaSet=`.** The console does
  not discover a topology.
- **Any other option**, and a Unix socket path.

```bash
secantus-mdb-admin "mongodb://db.internal:27018/?tls=true&tlsCAFile=/etc/secantus/ca.pem"
```

### From Python

The `SecantusDB` package installs the console as the command
`secantus-mdb-admin`, and `secantusdb.binary_path("secantus-mdb-admin")`
gives the path of the binary. `MongoServer` does not start a console; start
one beside it:

```python
import subprocess

from secantusdb import MongoServer, binary_path

with MongoServer() as server:
    console = subprocess.Popen(
        [str(binary_path("secantus-mdb-admin")), server.uri],
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        print(console.stdout.readline())   # admin console on http://127.0.0.1:53212/?t=TOKEN
        input("Enter stops the console and the server ")
    finally:
        console.terminate()
        console.wait()
```

This works with the in-process server (the default) and with the child
process (`MongoServer(embedded=False)`): either way the console is a
client of it on its port.

## The token

Every page needs the console's token. The console makes it from the
operating system's random source at each start, so restarting the console
ends every address that carried the old one. Restarting the server does
not change it. It is accepted three ways:

| Where | Form |
|---|---|
| The address | `?t=TOKEN`. The reply sets the cookie below, so only the first request needs it. |
| A request header | `X-Admin-Token: TOKEN`, for scripts. |
| A cookie | `secantus-admin-token`, `HttpOnly`, `SameSite=Strict`. |

The comparison takes the same time whether or not the token matches.
Without the token every address answers `401`, except two:

- `GET /healthz`, which answers JSON: `{"ok": true, "version": "...",
  "mongo_ok": true, "mongo_detail": "ok"}`. `mongo_ok` is whether the
  server answered a `ping`.
- `/static/...`, the console's own scripts and stylesheet.

```bash
curl -H "X-Admin-Token: $TOKEN" http://127.0.0.1:53212/db
curl http://127.0.0.1:53212/healthz
```

**Treat the token as a password.** On a server without `--auth`, whoever
has it can do through the console what any client of that server can do,
which is everything. It is in the console's standard output, in the address
bar, and in the browser's history for the one address that carried it.

## Logging in, on a server started with `--auth`

With [access control](authentication.md) on, the token only opens the
port. The console then asks for a database user: a name, a password and
the user's authentication database. The server checks them with
SCRAM-SHA-256, as it checks a driver's, and every page of that browser
session runs **as that user**, through the server's own access control.

- The console has no privileges of its own. A page the user's roles do
  not allow shows the server's refusal, with status `403`. The databases
  page lists what `listDatabases` answers that user.
- A leaked token alone gives nobody data: it reaches the login form.
- The console keeps no password. For as long as a session lasts it holds,
  in memory only, the salted key SCRAM derives from the password: it opens
  a second connection as the same user when a page needs one (a live feed,
  a long command), and reconnects after the server restarts, as a driver's
  connection pool does. If the user's password has changed since, that
  key no longer works and the session's pages say so: log out and in.
- A session ends when you log out, after 30 minutes without use, or when
  the console stops. At most 64 are held; the one used longest ago makes
  room for a new login.
- After three failed logins from one address the next is made to wait,
  from one second up to thirty.
- The first user is still created by a client on the server's own machine
  (`mongosh`, a driver), as on `mongod`. The console cannot create one,
  because it has no way around access control.

Without `--auth` there is no login, and a page runs as any client of such
a server does.

## Requests that change something

A request that is not a `GET` or a `HEAD` (every form, every button that
writes, logging in and out, and the query page's Run) must carry the token
in the `X-Admin-Token` header or in the form's hidden field. **The cookie
alone is refused** with `403`, so a page of another site, open in the same
browser, cannot make the console write. Such a request is also refused
when the browser says it came from another site (`Sec-Fetch-Site`,
`Origin`). The console's own pages do this themselves; a script has to
send the header:

```bash
curl -X POST -H "X-Admin-Token: $TOKEN" \
     --data-urlencode 'db=shop' --data-urlencode 'coll=orders' \
     --data-urlencode 'docs={"_id": 1}' \
     http://127.0.0.1:53212/insert
```

An address asked with a method it does not take answers `405`, with the
methods it does take in `Allow`. A request with the token may have a body
of up to 32 MiB (the documents of an insert or an edit); one without is
read to 64 KiB at most.

What the server refuses is shown in the server's own words and is never
reported as done: status `400` for a refused write, `403` when access
control refused it, `502` for a page whose command the server refused.

## The pages

Every page is the command a driver would run, as whoever is logged in.
Documents and replies are shown as canonical Extended JSON, in which
every value names its type (`{"$numberInt": "5"}`,
`{"$numberLong": "5"}`), so an `int32` and an `int64` are never shown
alike.

### Dashboard (`/`)

Uptime, connections, the six `opcounters` and the requests counted, as
tiles and four charts, from one `serverStatus` a second sent over
Server-Sent Events (`/events/metrics`). The charts start empty when the
page loads.

![The dashboard: live server metrics, operation counters and per-second charts.](screenshots/admin-dashboard.png)

### Server (`/server`)

What the server is: its address, its version and the MongoDB version it
answers as, its storage path and engine, its replica set name, and whether
access control and TLS are on.

![The Server page: what the server is and how it was started.](screenshots/admin-server.png)

### Databases and collections (`/db`, `/db/{db}`, `/db/{db}/{coll}`)

The databases `listDatabases` answers; a database's collections with their
document counts and sizes; a collection's documents, page by page, with a
filter and a sort. A database's page creates a collection (with any option
`create` takes), modifies one (`collMod`) and renames one, to another
database too. A collection's page edits and deletes a document, each in a
modal, the delete after its `_id` has been typed.

An edit replaces the document the editor was opened on and nothing else:
it cannot create a document or change an `_id`, and if the document was
changed or deleted by anyone else meanwhile the save is refused (`409`)
and what was typed is kept.

Pages are cut by `_id`, with no cursor held on the server between them, so
the filter must not name `_id`, and paging needs an `_id` that is an
ObjectId, a 32- or 64-bit integer, a string, a Decimal128 or binary data.

![The Databases page: every database with its collection and size totals.](screenshots/admin-databases.png)

![A database's collections, with document counts and storage sizes.](screenshots/admin-collections.png)

![The collection browser: paginated documents with a JSON viewer.](screenshots/admin-collection.png)

### Indexes and explain (`/db/{db}/{coll}/indexes`, `/db/{db}/{coll}/explain`)

**Indexes** lists a collection's indexes with their keys and what each is
(unique, sparse, hidden, partial, TTL, collation, `2dsphere` and the other
kinds), creates one, and drops one after its name has been typed. The
form's key and options go to the server as given: whether this server has
that kind of index is the server's to say, and its refusal is shown.
`_id_` is not offered for dropping.

**Explain** runs `explain` of a `find` (filter, sort, hint) with
`executionStats`, and shows the winning plan's stages as a tree, the
indexes they name, the documents returned and the keys and documents
examined, above the server's whole reply.

![The Indexes page: every index with its key and its kind.](screenshots/admin-indexes.png)

![Explain: the winning plan for a filter and a sort, stage by stage.](screenshots/admin-explain.png)

### Schema (`/db/{db}/{coll}/schema`)

A random sample of the collection (`$sample` of 100, 500 or 1,000
documents) and, for each field path in it, the share of sampled documents
that have it and the BSON types of its values with their counts. Types
carry the names `$type` gives them, so `int`, `long`, `double` and
`decimal` are four types. The field `b` of `a` and a field named `a.b` are
two rows, and the elements of an array are a step of their own (`[ ]`).

The work is bounded: at most 250,000 values walked, 500 distinct paths
listed, 16 levels entered, and no path listed whose names are longer than
512 bytes together. The page says so when a bound is reached.

![The Schema page: field paths with their BSON types across a sample of documents.](screenshots/admin-schema.png)

### Geo (`/db/{db}/{coll}/geo`)

For a collection with a `2dsphere` or `2d` index: a plot of the geometries
a random sample holds at the indexed field (`$sample` of 100, 200, 500 or
1,000 documents). GeoJSON `Point`, `LineString`, `Polygon`, their `Multi`
forms and `GeometryCollection` are drawn, and legacy coordinate pairs.

**It is a plot, not a map**: longitude across, latitude up, a plain grid,
no coastlines and no tiles, because the console fetches nothing from
anywhere. It holds at most 20,000 vertices; a document that would pass
that is counted and not drawn. Under it, the first 100 documents drawn are
listed with links to their pages.

![The Geo page: the geometries of a 2dsphere-indexed collection.](screenshots/admin-geo.png)

### Query (`/query`)

Runs a `find` (limit 50, at most 200), an `aggregate` (limit 200, at most
1,000) or any command, typed as Extended JSON. The command box is a shell:
nothing is filtered, and a refusal is shown with the server's whole reply.
The page leaves no cursor of its own open.

The last 50 submissions the server accepted are kept for each user (the
page lists 20). A user sees only their own. The history is the console's,
not the server's: it is kept in files on the console's machine, under
`--state-dir`, in a folder for each server address with one file for each
user. Nothing of it is written to the server, so a user who may only read
has a history too, and it does not follow you to another machine. The
default directory is `%LOCALAPPDATA%\SecantusDB\admin` on Windows,
`~/Library/Application Support/SecantusDB/admin` on macOS, and
`$XDG_STATE_HOME/SecantusDB/admin` (or `~/.local/state/SecantusDB/admin`)
elsewhere; on Unix the files are readable by their owner only.
`--no-history` keeps none. Credentials are not kept: a value under a
key named like one (`pwd`, `password`, `secret`, `token`, `apiKey` and the
like, at any depth), the payload of a `saslStart`, `saslContinue` or
`authenticate`, and the console's own token are stored as `"<redacted>"`.

![The Query page running a find, with results and the query history.](screenshots/admin-query.png)

### Insert (`/insert`)

Inserts one document, a JSON array of documents, or one document a line,
into a named collection. An insert that fails part-way says how many went
in.

![The Insert page: one document or an array, written to any collection.](screenshots/admin-insert.png)

### Users and roles (`/users`, `/roles`)

**Users**: the users of a database; create one, change a password, replace
a user's roles, drop one behind its typed name. **Roles**: the roles of a
database and what each allows, the server's own included; create, change
and drop a role. On a server without `--auth` the Users page says that
access control is off.

A password typed here goes to the server in the logged-in user's own
`createUser` or `updateUser` and is kept nowhere: not in an address, a log
line, the query history or a reply.

![The Users page: the users of a database with their roles.](screenshots/admin-users.png)

![The Roles page: every role and what it allows.](screenshots/admin-roles.png)

### Change stream (`/changestream`)

Watches a collection, a database or the whole server, and shows each event
as it arrives, newest first, at most 200, over Server-Sent Events
(`/events/changes/{scope}`). `fullDocument`, `fullDocumentBeforeChange`,
`resumeAfter`, `startAfter`, `startAtOperationTime` and a pipeline of
further stages go to the server as given. An event's resume token can be
copied and the stream opened again from just after it. The stream's cursor
is killed when the page is left.

At most 16 live feeds (dashboards and change streams together) are served
at once; one more is answered `503` with `Retry-After`.

![The change stream page: live insert, update and delete events with resume tokens.](screenshots/admin-changestream.png)

### Connections and cursors (`/connections`, `/cursors`)

**Connections**: what `currentOp` answers, refreshed every 5 seconds, with
**Kill** (`killOp`) behind the typed opid. **Cursors**: the open cursors,
with **Kill** (`killCursors`) behind the typed namespace. The console's
own connections and change streams are in both lists, marked
`this console`.

![The Connections page: current clients, with a kill control for each operation.](screenshots/admin-connections.png)

![The Cursors page: open cursors and what opened each.](screenshots/admin-cursors.png)

### Oplog (`/oplog`)

The newest entries of `local.oplog.rs`, with a window (50, 500 or 5,000),
the kinds of entry and a namespace to look for. It is read with a `find`
each time: nothing tails the oplog.

![The Oplog page: recent entries with their operation, namespace and timestamp.](screenshots/admin-oplog.png)

### Profiler (`/profiler`)

A database's profiling level and the server's `slowms` and `sampleRate`,
changed with the `profile` command, and the newest 50 entries of that
database's `system.profile`.

![The Profiler page: the profiling level and the operations it recorded.](screenshots/admin-profiler.png)

### Maintenance (`/maintenance`)

**Force checkpoint** (`fsync`), **Prune oplog**
(`secantusAdmin.pruneOplog`) and **Prune TTL** (`secantusAdmin.pruneTtl`);
**Validate** and **Compact** for a named collection, with the server's
reply shown whole; and a danger zone that drops a database behind its
typed name, or a collection behind its typed namespace. `compact` has a
`force` box, which a replica-set primary needs, as on `mongod`.

![The Maintenance page: checkpoint, prune, validate, compact and drop.](screenshots/admin-maintenance.png)

### Logs (`/logs`)

The lines `getLog` keeps, newest first, refreshed every 2 seconds.

![The Logs page: the server's recent log lines.](screenshots/admin-logs.png)

### Backup (`/backup`)

Three commands, each run by the server process on the server's machine:

| Control | Command | What it does |
|---|---|---|
| Write backup archive | `secantusAdmin.backupArchive` | Writes a `.tar.gz` of a checkpoint to the path typed. |
| Extract an archive | `secantusAdmin.restoreArchive` | Extracts an archive into the directory typed. |
| Take a base snapshot | `secantusAdmin.archiveBaseSnapshot` | Takes a base snapshot for [point-in-time recovery](recovery.md). |

**Every path on the page is a path on the machine the server runs on.**
The console passes what was typed to the command; it never opens, lists,
reads or writes a file itself. Extracting over a directory that is not
empty needs a box ticked and the directory typed a second time. The server
refuses a path that is its own data directory or inside it.

![The Backup page: write an archive, extract one, take a base snapshot.](screenshots/admin-backup.png)

### Errors

A request that fails is answered with an ordinary page: the sidebar, what
the server said, and a way back.

![The error page: what went wrong, with the sidebar and a way back.](screenshots/admin-error.png)

## What it deliberately does not do

- **No TLS.** The console is plain HTTP. On `127.0.0.1` that stays on the
  machine. Bound anywhere else with `--bind`, the token and
  everything the console shows cross the network unencrypted; the console
  warns once at startup. To reach a console on another machine, forward
  the port over SSH (`ssh -L 8765:127.0.0.1:8765 host`) or put a TLS
  proxy in front of it.
- **No other server.** The console administers the server it was started
  for. There are no saved connections and no target switching; start a
  second console for a second server.
- **No map tiles.** The Geo page is a plot. Nothing on any page is
  fetched from another origin.
- **No restore into the running server.** An archive is extracted into a
  directory, which you then start a server on. A running server's store
  is never restored into.
- **No point-in-time restore command.** The server has no
  `restoreToTimestamp` command. The Backup page shows the offline command
  to run on the server's machine instead:

  ```bash
  secantusd-mdb restore --source SOURCE --target-dir NEW_DIRECTORY --to-timestamp SECONDS[,ORDINAL]
  ```

  `secantusd-mdb restore --help` has the rest; see
  [Recovery](recovery.md).
- **No `mongodump` or `mongorestore`**, no list of the files in a backup
  directory, and no default backup directory: none of these is a command
  of the logged-in user.
- **No Content-Security-Policy header yet.** Replies carry
  `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`,
  `Referrer-Policy: no-referrer` and `Cache-Control: no-store`.
- **No console for `secantusd-pg`.**

## Security notes

Stated plainly, so that you can decide where to turn the console on:

1. **Without `--auth` the token is the only guard**, and it guards
   everything the server can do, the command box and `dropDatabase`
   included. Run the console on loopback, on a machine whose users you
   trust.
2. **The token is printed** on the console's standard output and is in the
   address that opens the console. Anyone who can read that output, the
   process's supervisor log, or the browser's history has it until the
   console restarts. The cookie and the header keep it out of every later
   address.
3. **Plain HTTP.** See above: never bind it to a network you do not
   control without a tunnel or a TLS proxy.
4. **Under `--auth`, a session is as powerful as its user.** A user with
   `root` can drop databases from a browser tab. The write gate stops
   another site from using that tab; it does not stop the person at the
   keyboard.
5. **Paths on the Backup page are the server process's**, on the
   server's machine, wherever the console runs. A user who may
   run `secantusAdmin.backupArchive` can make the server write a file
   wherever the server's operating-system account can. That is the
   command's privilege, which the console does not widen and cannot
   narrow. A directory another server is running on is not detected.
6. **Stored data is hostile text, and is treated as text.** Names,
   documents and error messages are escaped by the template engine; no
   page builds markup or script from them. The Geo plot is drawn from
   numbers the server parsed, never from a stored string.
7. **The console can be made to work.** A page runs a real command: a
   sample, an `explain`, a `validate`. Each has a bound of its own where
   one is possible (sample sizes, limits, `maxTimeMS` on a sample), but a
   command typed into the query page runs as typed.
8. **It is a beta**, as the server is. No outside audit has been made of
   it.

## Scripting it

Every page is a `GET` that a script can read with the header, and every
write is a form post. There is no separate JSON API: a script that needs
data should talk to the server with a driver, which is what the console
does on your behalf.

```python
import urllib.request

# The address the console printed: http://127.0.0.1:53212/?t=TOKEN
base, token = "http://127.0.0.1:53212", "TOKEN"
request = urllib.request.Request(f"{base}/db", headers={"X-Admin-Token": token})
print(urllib.request.urlopen(request).read())
```

## Regenerating the screenshots

`scripts/admin_screenshots.py` starts a `secantusd-mdb` on a temporary
store and a `secantus-mdb-admin` pointed at it, seeds the server with a
fictional shop dataset, drives every page in headless Chromium and writes
`docs/screenshots/admin-*.png`. It rewrites the machine's paths, its host
name and the console's token out of each page before the picture is
taken. It needs both binaries built (`./inv rust-binary-build` and
`./inv rust-admin-build`, or `SECANTUSDB_BIN` and `SECANTUS_ADMIN_BIN`):

```bash
uv sync --extra screenshots
uv run playwright install chromium   # once
uv run python -m invoke admin-screenshots
```

`--only <slug>` captures one page (`--list` prints the slugs), `--out
<dir>` writes somewhere else, and `--headed` shows the browser. The script
fails if a page logs a script error and reports a page photographed in an
empty state. `tests/test_docs_screenshots.py` checks that every page in
the script has an image and a reference here; it cannot tell a stale image
from a fresh one, which is why regenerating is a release step.
