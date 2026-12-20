### The admin console, built into the MongoDB server

`secantusd-mdb --admin-port 0` serves an admin console on a second port: a
web page for browsing the server it runs in. The server prints its address
after the usual `listening on` line, as `admin console on
http://127.0.0.1:PORT/?t=TOKEN`, and that address opens it. This is the first
slice of moving the admin UI out of the deprecated Python package and into
the server binaries (`tasks/plan-rust-admin-ui.md`), so that the console
ships wherever the server does. It is read-only so far: the dashboard (one
`serverStatus`, read when the page loads), the databases, each database's
collections with their document counts and sizes, a collection's documents
page by page with a filter and a sort, one document on its own, and a page
describing the server. Writing, indexes, the query page, the live dashboard
feed and the rest of the Python console's pages follow in later releases;
the sidebar lists them without linking them.

The console is off unless `--admin-port` (or `[admin] port` in
`secantusd.toml`) is given, and binds `127.0.0.1` unless `--admin-bind` says
otherwise. Every page needs the token, which is made from the operating
system's random source at each start: in the address the server prints, in an
`X-Admin-Token` header, or in the cookie the first request sets. Only
`/healthz` and the page's static files are served without it.

On a server started with `--auth` the token only opens the port, and the
console asks for a database login: a user name, a password and the
authentication database. The server checks them with its own SCRAM-SHA-256,
the console acting as a driver does, and every page of that browser session
then runs as that user through the server's access control. A page the
user's roles do not allow shows the server's refusal, with status 403; the
databases page lists what `listDatabases` answers that user. A leaked token
gives nobody data. The console keeps no password and has no privileges of
its own. Sessions are in memory: they end at log-out, after 30 idle minutes,
and with the server, and at most 64 are held. Failed logins from one address
are slowed down after the third. Without `--auth` there is no login.

#### Added

- `secantus-admin` (new crate): the console's HTTP listener (`tiny_http`,
  synchronous), token gate, page templates (the Python console's, rendered
  by `minijinja` and compiled into the binary, auto-escaped) and static
  files. It reaches a server only through its `Backend` trait and the
  `Connection`s that opens, one for each logged-in session. `scram` is the
  client half of SCRAM-SHA-256 (RFC 7677), which the login runs against the
  server's `saslStart` / `saslContinue`, checking the server's signature.
- A request that changes something (`POST /login` and `POST /logout`, so
  far) must carry the token in the `X-Admin-Token` header or the form's
  hidden field, and is refused when the browser says it came from another
  site (`Sec-Fetch-Site`, `Origin`): the cookie alone is not enough.
- `secantus-auth`: `salted_password`, the SASLprep-then-PBKDF2 step both
  ends of a SCRAM conversation share. `derive_credentials` is built on it
  and answers as before. (The PostgreSQL server links this crate too.)
- `secantus-server`: `--admin-port PORT` and `--admin-bind ADDR`, `[admin]
  port` / `bind` in the configuration file, `RunningServer::start_admin`,
  and the `Backend` implementation over command dispatch: a console
  connection is a connection without a socket, with its own authentication
  state, and its commands pass the same access control as a client's.
- `secantusd-mdb`: starts the console when asked, prints its address, warns
  when it is bound off loopback, and fails to start when its port cannot be
  had.
- Tests: `crates/secantus-admin/tests/console.rs`,
  `crates/secantus-server/tests/admin.rs` and
  `tests/test_rust_admin_console.py` (the real binary, read over HTTP).
- A user whose name holds `,` or `=` can authenticate with SCRAM, as on
  mongod 8.2.11. The server looked up the name as the client encoded it
  (`a=2Cb`), so such a user was refused by every driver
  (tests/test_rust_admin_console.py::test_under_auth_a_user_named_with_a_separator_logs_in).
  The change is in `secantus-auth`, which the PostgreSQL server links too.
