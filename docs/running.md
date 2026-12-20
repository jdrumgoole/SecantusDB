# Running the MongoDB server

```bash
secantusd-mdb --host 127.0.0.1 --port 27017 --storage-path ./secantus-data
```

The daemon prints `secantusd-mdb listening on <host>:<port>` once the accept
loop is up, runs until SIGINT/SIGTERM or the `shutdown` command, and shuts
WiredTiger down cleanly on exit. `--port 0` binds an OS-assigned port.

Every flag, the `secantusd.toml` file and where it is looked for, the
environment variables, the ready line and the exit codes are in
[Configuration](configuration.md). `secantusd-mdb restore` is
[point-in-time recovery](recovery.md); authentication is in
[Authentication](authentication.md) and TLS in
[Configuration](configuration.md#tls).

```{note}
This page is about `secantusd-mdb`. The PostgreSQL server's command line is
in [The PostgreSQL server](postgres-server.md).
```

## Running it as a service

`secantusd-mdb service install` runs the server in the background for your
user, started at login, under the operating system's own service manager:
a launchd LaunchAgent on macOS, a systemd user unit on Linux. That is how
mongod's packages run mongod too; the server itself stays a foreground
process, and the service manager stops it with SIGTERM, so WiredTiger
closes cleanly.

```bash
secantusd-mdb service install --port 27017      # start it, now and at every login
secantusd-mdb service status                     # running? listening where?
secantusd-mdb service uninstall                  # stop it; keeps the data
```

`install` copies the binary it was run as to `~/.secantus/bin`, so the
service keeps working after the virtualenv or download it came from is
gone, writes the service file, starts the service and waits until the
server says it is listening. The options after `install` are the server's
own (any flag in [Configuration](configuration.md#command-line-flags));
without `--storage-path` or `--dbpath` the store is `~/.secantus/data`, and
`~/.secantus/secantusd.toml` is read as usual. Running `install` again
replaces the service (a new binary, new options) and keeps the data.
`--dry-run` prints the service file and the commands without doing anything.

| What | Where |
| --- | --- |
| The binary the service runs | `~/.secantus/bin/secantusd-mdb` |
| The store (default) | `~/.secantus/data` |
| The server's output | `~/.secantus/secantusd-mdb.log` |
| The service file (macOS) | `~/Library/LaunchAgents/com.secantusdb.secantusd-mdb.plist` |
| The service file (Linux) | `~/.config/systemd/user/secantusd-mdb.service` |

As with mongod's own unit and Homebrew's plist, the service does **not**
restart a server that exits: a database that stopped on an error stays
down where its log can be read. The service raises the open-file limit to
64000 (mongod's packaged value; launchd's default is 256) and gives the
server time to close cleanly before it is killed: 60 seconds under launchd
(the most launchd allows; its default is 5) and 90 under systemd. `status`
exits 0 when the service is running and 3 when it is not. On Linux a user
service stops at logout unless lingering is on
(`loginctl enable-linger $USER`). On Windows the service is a Service
Control Manager service, as `mongod --install` makes: see
[Production](production.md#windows-service). A system-wide `systemd` unit
you write yourself is in [Production](production.md#systemd-service-unit).

## Slow operations

An operation that runs for 100 ms or longer writes one line to the log, at
`INFO`, as `mongod` does:

```text
[2026-10-09T19:10:59Z INFO  secantus_server] Slow query {"type":"command","ns":"bench.stall","command":"insert","ctx":"conn3","ninserted":100,"workingMillis":1717,"durationMillis":1717}
```

The same lines are in the `getLog` buffer. `workingMillis` leaves out time an
awaitData `getMore` spent waiting for new data, so an idle change stream logs
nothing. A failed operation carries `"ok":0` with `errCode` and `errName`.

The threshold is the `profile` command's `slowms`, and `sampleRate` thins the
lines. Both are server-wide and last until the server stops:

```python
client.admin.command("profile", 0, slowms=20)   # log anything over 20 ms
```

The line says which operation was slow and for how long. It does not say where
in the storage engine the time went, which `mongod`'s line does.

## Topology persona

By default the server advertises itself in `hello` as the primary of a
single-node `secantus` replica set — a deliberate fiction that makes
drivers' topology machinery accept change streams. There are no other
members and no elections. `--standalone` switches to a plain standalone
`hello` for tests and drivers that behave differently against replica
sets (the Java driver's `getSecondary()` helper, for example, spins
forever against a replica-set persona with no secondary).
