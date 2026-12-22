### The admin console is a program of its own: `secantus-mdb-admin`

The MongoDB server's admin console is no longer part of `secantusd-mdb`.
It is a separate binary, `secantus-mdb-admin`, that connects to a running
server over the MongoDB wire protocol, as a driver does, and serves the
same pages on a port of its own. The built-in form (`--admin-port`) was
never in a release; this replaces it before the first release that would
have carried it, and the earlier entries of this release that describe
`--admin-port` and `MongoServer(admin=True)` are superseded by this one.

```bash
secantusd-mdb --port 27018 --storage-path ./data
secantus-mdb-admin mongodb://127.0.0.1:27018
# admin console on http://127.0.0.1:53212/?t=TOKEN
```

#### Added

- **`secantus-mdb-admin [OPTIONS] [URI]`**, the binary of the
  `secantus-admin` crate. `URI` is the one server to administer
  (`mongodb://host[:port]`, default `mongodb://127.0.0.1:27017`);
  `--port` (default: a free one) and `--bind` (default `127.0.0.1`) place
  the console; `--state-dir` and `--no-history` govern the query history;
  `--log-level`, `--help`, `--version`. It prints
  `admin console on http://ADDR/?t=TOKEN` and runs until Ctrl-C or
  `SIGTERM`. It links no WiredTiger and opens no store, so it runs on the
  server's machine or another.
- **TLS to the server** from the connection string: `tls=true` with
  `tlsCAFile`, `tlsCertificateKeyFile`, `tlsAllowInvalidCertificates`,
  `tlsAllowInvalidHostnames`, `tlsInsecure`. `tls=true` with neither a CA
  file nor `tlsAllowInvalidCertificates` is refused rather than left
  unchecked.
- **It ships beside the server.** The release archives
  (`secantusdb-<version>-<target>.tar.gz`) carry `secantus-mdb-admin` next
  to `secantusd-mdb`, and the `SecantusDB` wheels carry it with a
  `secantus-mdb-admin` command when the archive they are built from has
  it; `secantusdb.binary_path("secantus-mdb-admin")` is its path.
  `./inv rust-admin-build` builds it from a checkout.
- **The console outlives its server.** When the server stops, the console
  goes on running: `/healthz` reports `"mongo_ok": false`, the pages say
  the server cannot be reached, and they answer again once a server is
  back at that address. Under `--auth` a session reconnects as its user
  without asking for the password again: for as long as the session
  lasts the console holds SCRAM's salted key in memory, never the
  password.

#### Changed

- **The query page's history is kept by the console, not in the server.**
  It is in files under the console's state directory (`--state-dir`;
  by default `%LOCALAPPDATA%\SecantusDB\admin`,
  `~/Library/Application Support/SecantusDB/admin` or
  `$XDG_STATE_HOME/SecantusDB/admin`), a folder for each server address
  and a file for each user, readable by their owner only on Unix. The
  console writes nothing of its own to the server, so a user who may only
  read has a history too. Credentials are blanked before anything is
  kept, as before.
- **A `shutdown` typed into the query page** is answered by the server
  closing the connection, as `mongod` answers a driver. The page reads
  that as the command working and says so; the console stays up.
- **The console's own connections** on the Connections page are known by
  the connection ids the server gave them.
- The token is the console's: restarting the console makes a new one,
  restarting the server does not.
- A connection string that asks for what the console does not do is
  refused by name, not ignored: credentials in the string (log in on the
  console's page), a list of hosts, `mongodb+srv://`, `replicaSet` and
  any other option.

#### Removed

- `secantusd-mdb --admin-port` and `--admin-bind`, and the `[admin]`
  section of `secantusd.toml`. The server no longer links the console.
- `MongoServer(admin=..., admin_port=...)` and its `admin_url`,
  `admin_address` and `admin_token` in the `secantusdb` launcher, and
  `admin_port` on the in-process extension. Start `secantus-mdb-admin`
  beside the server with `server.uri`.
- `local.secantus.adminQueryHistory` is no longer written or read.

#### For contributors

- `secantus-admin` now depends on `secantus-core` (for the literal BSON
  decoder) and `rustls`; `secantus-server` depends on it only for its
  tests (`tests/admin.rs` drives the console against a server over the
  wire, `tests/tls.rs` over TLS).
- `tests/test_rust_admin_console.py` and its browser twin start both
  programs: `SECANTUSDB_BIN` and `SECANTUS_ADMIN_BIN` name them, and CI
  builds the console in each step that runs them.
  `scripts/admin_screenshots.py` takes `--console`.
