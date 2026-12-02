### The Rust MongoDB server listens on a Unix domain socket

As mongod does, the server now listens on `/tmp/mongodb-<port>.sock` beside its
TCP address, so a client on the same machine can connect through the file
system. It is on by default, for the in-process servers that Python and Rust
programs embed as well. `--unixSocketPrefix` puts it in another directory,
`--filePermissions` sets its mode (0700 by default) and `--nounixsocket` turns
it off.

The socket follows the same rules as TCP: access control, the localhost
exception, and TLS, which is required on both when it is on. The file is
removed when the server stops. A server that is killed leaves it behind, and
the next one on that port replaces it.

#### Added

- `secantus-server`: the socket, `ServerConfig::unix_socket` and the three
  options, which `getCmdLineOpts` reports. It is first, as on mongod, in the
  new `Listening on` log lines (23015) and in FTDC's `transportLayerStats`. A
  socket that cannot be made stops the start with mongod's exit code. Closes
  RM-690 (`tests/backlog/test_rm_690_unix_socket.py::test_the_socket_serves_and_names_its_client`
  and the rest of that file; `crates/secantus-server/tests/tls.rs`). FTDC's
  `tcmalloc` section is left out by decision: the server runs mimalloc. The
  log lines close part of RM-305
  (`tests/backlog/test_rm_001_028.py::test_startup_says_what_it_listens_on`).
