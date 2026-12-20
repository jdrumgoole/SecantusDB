# Plan: the admin console, in Rust, inside the servers

Decided by Joe on 2026-12-20, when asked whether `docs/admin.md` and
`docs/opsboard.md` should stay published: "Rewrite those tools in rust and
include them in the packages". Three follow-up decisions, the same day:

1. **The admin UI now, the ops board later.** The ops board runs this
   repository's `invoke` tasks, so a packaged one needs a purpose of its own;
   that is decided after the admin UI ships.
2. **Built into the server.** `secantusd-mdb` serves the console itself on a
   second port when asked to. No separate binary. It administers only the
   server it runs in.
3. **MongoDB first, then PostgreSQL.** The MongoDB console is a port of the
   Python one, page for page. The PostgreSQL console has no design to port
   and is built afterwards on the same web layer.

## What is being ported

`src/secantus/admin/` (the deprecated Python package; it stays where it is
until the port is complete): 6,865 lines of Python, 5,125 of templates, JS
and CSS, 77 routes in 17 routers, two WebSocket feeds. It is a FastAPI app
that talks to a server as a pymongo client and renders Jinja templates with
htmx, Alpine, Chart.js and Leaflet.

## Design

- **A new crate, `secantus-admin`**, in the clean workspace (no WiredTiger,
  like `secantus-auth`). It holds the HTTP server, the token gate, the
  templates and static files (compiled in), and the page handlers.
- **The pages reach the server through one trait**, `Backend`: run a command
  document against a database and get the reply document. `secantus-server`
  implements it over `secantus_commands::dispatch`, in-process. The crate
  never opens storage itself.
- **Under `--auth` the console asks for a database login** (Joe,
  2026-12-20, chosen over "the token is enough" and over "no console under
  `--auth`"). The token still guards the port; behind it a login form takes
  a user name, password and authentication database, the server checks them
  with its own SCRAM, and every command of that browser session runs as that
  user with that user's roles, through the server's own access control. A
  leaked token then gives nobody data. Without `--auth` there is no login
  and commands run as they do for any client of such a server. The PostgreSQL server will
  implement its own trait for its own pages; the HTTP layer, the gate and
  the page chrome are shared.
- **Synchronous, one thread per connection**, as the rest of the server is:
  the console's own listener (`tiny_http` until 2026-12-20, dropped for a
  race in its connection pool that stalled a browser's parallel
  connections). No async runtime enters the server.
- **`minijinja` renders the existing Jinja templates.** They use `extends`,
  `include`, `from ... import`, one macro and ten filters, all of which it
  supports; `humanize_bytes` is registered as a custom filter.
- **The two WebSocket feeds become Server-Sent Events** (`/events/metrics`,
  `/events/changes/<scope>`): one-way, plain HTTP, no extra dependency.
- **Off by default.** `--admin-port N` (config `[admin] port`) turns it on;
  `--admin-bind` defaults to `127.0.0.1`. The gate is the Python one's: a
  per-launch token, accepted from `?t=`, the `X-Admin-Token` header or the
  cookie the first request sets, compared in constant time; `/healthz` and
  `/static/` are open. The server prints the URL with its token at start.
  `MongoServer(admin=True)` in the wheel's launcher passes the flag and
  exposes the URL.
- **Left out on purpose**, because the console is now the server's own: the
  connection targets and "switch server" page, and starting or stopping an
  embedded server (`server.py`, `targets.py`, `swap.py`, `embedded.py`,
  `launcher.py`). The query history, which the Python app kept in SQLite
  under `~/.secantus/`, is kept in the server's own store.

## Slices

Each is one PR, with Rust tests of the handlers over a real server and a
pytest file that drives the pages over HTTP. `scripts/admin_screenshots.py`
moves to the Rust console in the last slice, when every page it captures
exists.

1. The crate, the gate, static files, the page chrome; `--admin-port`;
   `/healthz`; dashboard shell; databases, collections, collection browse
   and document view; server information.
2. Writes on those pages: create, `collMod` and rename a collection; insert,
   edit and delete a document; the insert page.
3. Indexes (list, create, drop) and explain.
4. The query page (`find`, `aggregate`, `runCommand`) and its history.
5. Live feeds over SSE: dashboard metrics and charts, the change stream page.
6. Operations: connections and cursors (list, kill), profiler, logs, oplog.
7. Users and roles.
8. Maintenance (fsync, prune, drop) and backup, archive, restore and
   point-in-time restore.
9. Schema sampling and the geo map.
10. Packaging and docs: `MongoServer(admin=True)`, `docs/admin.md` rewritten
    for the packaged console, the screenshot task pointed at it, and the
    Python `secantus.admin` removed from what the docs and README describe.

Then the PostgreSQL console (its own plan, on the other server's session),
and the ops board decision.
