# Configuration

This page is the configuration reference for the MongoDB server,
`secantusd-mdb`: its `secantusd.toml` file, every command-line flag, its
environment variables and its exit codes. The PostgreSQL server,
`secantusd-pg`, has no `secantusd.toml`; its command line and settings are in
[The PostgreSQL server](postgres-server.md).

`secantusd-mdb` reads a `secantusd.toml` configuration file for the settings
that would otherwise be passed on every invocation. Command-line flags still
work and **override** any value set in the file.

## Precedence

```
built-in defaults  <  secantusd.toml  <  explicit CLI flag
```

Concretely:

* If you pass nothing, the daemon behaves exactly as it always has.
* If a `secantusd.toml` is on the auto-discovery path, its values
  replace the built-in defaults — but each key in the file is
  optional, so anything you don't set keeps the default.
* If you pass `--port 27018` on the command line, that wins over
  whatever `[server] port` says in the file.

## File location

When you don't pass `--config`, the server searches:

1. `./secantusd.toml` — same directory you ran `secantusd-mdb` from
2. `~/.secantus/secantusd.toml` — per-user
3. `/etc/secantus/secantusd.toml` — system-wide

First hit wins; if no file is found, all defaults apply. Pass
`--config /path/to/secantusd.toml` to load a specific file
(disables auto-discovery). The legacy file name `secantusdb.toml` is still
found at each location.

## Schema

```toml
[server]
host = "127.0.0.1"
port = 27017
storage_path = "./secantus-data"
log_level = "INFO"        # DEBUG | INFO | WARNING | ERROR
auth = false              # true requires authentication on every non-handshake command
standalone = false        # true drops the single-node replica-set advertisement
enable_test_commands = false    # mongod's enableTestCommands (configureFailPoint and the like)

[oplog]
min_retention_hours = 0.0       # mongod's --oplogMinRetentionHours: no entry younger than this is truncated, whatever the size
# size_mb = 192                 # a new store's oplog size in MB (mongod's --oplogSize); the oplog is held to it in bytes
noop_heartbeat_seconds = 0.0    # 10.0 to advance cluster time during quiet stretches

[storage]
# cache_size = "4G"             # WiredTiger cache; default is mongod's (see "Sizing" below)
session_max = 1000              # WT session cap; one per client connection
ttl_sweep_seconds = 60.0        # TTL monitor cadence (mongod default)
sync_on_commit = false          # see "Durability" below
log_file_max = "128MB"          # size of one WiredTiger log file, allocated in full
# block_compressor = "snappy"   # new collections: snappy | zlib | zstd | none | lz4 (not Windows)
# write_tickets = 128           # fix the write ticket pool; default: mongod's throughput probing
# checkpoint_seconds = 60       # seconds between checkpoints
# data_nonlogged = true         # a new store's logging mode; see the flag table
# oplog_nonlogged = false

[tls]
cert_file = "/path/to/server.crt"   # PEM cert chain; both keys must be set together
key_file  = "/path/to/server.key"   # matching PEM private key
ca_file   = "/path/to/ca.crt"       # optional: enables mTLS (verifies client certs)
require_client_cert = false         # optional: true rejects clients without a cert

[admin]
# port = 0                          # serve the admin console on this port (0: a free one); unset: no console
bind = "127.0.0.1"                  # the address the console binds; it is plain HTTP
```

Every key is optional. An unknown key or table stops the server at startup
(exit code 2) with a message naming it, so a typo such as `cache_seize` is
caught and not silently ignored. The oplog archive directory has no key:
it is `--oplog-archive-dir` on the command line only, and `[oplog]
archive_dir` is refused as unknown.

## Durability — `sync_on_commit`

`[storage] sync_on_commit` (`--sync-on-commit`) decides when a commit's
journal record reaches the disk.

* **`false` (default)** — `mongod`'s model. Every commit is journaled, and
  the journal is synced every 100 ms, as `mongod`'s journal flusher does. A
  journaled write (`j: true`, or the default `w: "majority"` of the
  one-member replica set) waits for that sync before it is acknowledged, so
  it survives a crash or a power loss. A write acknowledged with
  `{w: 1, j: false}` in the last ~100 ms before a crash can be lost, as on
  `mongod`.

* **`true`** — every commit syncs the journal before it returns, and every
  write is acknowledged as a journaled one whatever its write concern. The
  throughput cost is large on small-document insert workloads.

Leave it `false` unless clients write with `j: false` and need those writes
to survive a power loss. [Recovery](recovery.md) describes what a restart
after a crash does.

## Sizing — `cache_size`

`cache_size` is a unit-suffixed string passed straight to WT's
`cache_size` config:

The default is `mongod`'s own: **half of the memory left after the first
gigabyte, and at least 256 MB**. On Linux a container's memory limit (cgroup)
counts as the machine's memory. Where the memory cannot be read (Windows),
it is `4G`.

| Value | Sized for |
|---|---|
| `"256M"` | Small dev box; working set is a few MB |
| `"1G"` | Single-app local dev |
| `"4G"` | Modest production single-node |
| `"8G"` or more | Larger working sets; tune to fit the hot doc subset |

Bigger cache = more of the working set lives in RAM = better hit
rates = less disk I/O. There's no point sizing the cache larger
than your dataset; WT won't fault more in than it has rows for.

## TLS

`[tls] cert_file` and `[tls] key_file` (`--tls-cert-file`,
`--tls-key-file`) make the server speak TLS, with
[rustls](https://github.com/rustls/rustls). Both must be set or neither:
one without the other stops the server at startup (exit code 2).

With TLS on, every connection is TLS from its first byte; a client that
does not speak TLS cannot connect. Clients connect with
`mongodb://host:port/?tls=true&tlsCAFile=<ca>`: `tls=true` asks for TLS and
`tlsCAFile` names the CA the server's certificate is checked against. Leave
`tlsCAFile` out when the certificate is from a publicly trusted CA.

Protocol versions and cipher suites are rustls's defaults (TLS 1.2 and 1.3)
and are not configurable.

**Rotating a certificate needs no restart.** After replacing the files, run
`rotateCertificates`, as on `mongod`: the server reads the certificate, key
and CA files again and uses them for new connections. A file that does not
load is an error (140 `InvalidSSLConfiguration`) and the certificate in use
stays.

```python
client.admin.command("rotateCertificates")
```

### mTLS — verify client certificates

`[tls] ca_file` (`--tls-ca-file`) makes the server ask each client for an
X.509 certificate and refuse one that does not chain to a CA in that file.

```toml
[tls]
cert_file = "/etc/ssl/server.crt"
key_file  = "/etc/ssl/server.key"
ca_file   = "/etc/ssl/client-ca.crt"
require_client_cert = true          # reject clients without a cert
```

* **`require_client_cert = false`** (default) — a certificate a client
  offers is verified, and a client that offers none still connects (useful
  for a staged rollout).
* **`require_client_cert = true`** — a client with no valid certificate is
  refused in the TLS handshake.

Clients connect with
`?tls=true&tlsCAFile=<ca>&tlsCertificateKeyFile=<combined.pem>`, where
`combined.pem` is the client's certificate chain followed by its private
key. `ca_file` or `require_client_cert` without `cert_file` and `key_file`
stops the server at startup.

A verified certificate says the client is an approved one. To say which
user it is, either keep SCRAM as well, or use the `MONGODB-X509` mechanism,
where the certificate's subject is the user name. See
[Authentication](authentication.md).

A server started from a Rust program takes the same settings as
`Server::builder().tls(...)`: see [Embedded in your application](embedded.md).

## Example

A minimal production-shaped config:

```toml
# /etc/secantus/secantusd.toml
[server]
host = "127.0.0.1"        # behind nginx for TLS termination
port = 27017
storage_path = "/var/lib/secantus/data"
auth = true               # SCRAM users provisioned via createUser

[storage]
cache_size = "4G"
sync_on_commit = true     # j:true durability — the box has a real UPS

[oplog]
min_retention_hours = 24.0   # keep a day of oplog, generous for resume tokens
noop_heartbeat_seconds = 10.0
```

The full example file ships in the repo at
[`secantusd.toml.example`](https://github.com/jdrumgoole/SecantusDB/blob/main/secantusd.toml.example).

## Command-line flags

```text
secantusd-mdb [OPTIONS]
secantusd-mdb service install|uninstall|status [...]   # run as a background service
secantusd-mdb restore [...]                            # point-in-time recovery
```

Both `--flag value` and `--flag=value` work. A flag overrides the same key
in `secantusd.toml`. "—" in the TOML column means the setting is
command-line only.

### Server

| Flag | TOML key | Default | Meaning |
|---|---|---|---|
| `--config PATH` | — | auto-discovered | The `secantusd.toml` to read; disables auto-discovery. |
| `--host HOST`, `--bind_ip HOST` | `[server] host` | `127.0.0.1` | Bind address. A comma list binds each IPv4 address, as `mongod` does without `--ipv6`. |
| `--bind_ip_all` | — | off | Bind every IPv4 address (`--bind_ip '*'`), as `mongod`'s does. It wins over `--bind_ip`. |
| `--port N` | `[server] port` | `27017` | TCP port. `0` picks a free port and prints it on the ready line. |
| `--storage-path PATH`, `--dbpath PATH` | `[server] storage_path` | `./secantus-data` | The data directory. Created if missing. |
| `--auth` | `[server] auth` | off | Require authentication. See [Authentication](authentication.md). |
| `--standalone` | `[server] standalone` | off | Answer `hello` as a standalone, not as the single-node `secantus` replica set. Change streams and transactions need the default. |
| `--enable-test-commands` | `[server] enable_test_commands` | off | `mongod`'s `enableTestCommands`: `configureFailPoint` and the other test-only commands. |
| `--setParameter NAME=VALUE` | — | | A parameter `mongod` takes only at startup: `localLogicalSessionTimeoutMinutes`, `logicalSessionRefreshMillis`, `disableLogicalSessionCacheRefresh`, `TransactionRecordMinimumLifetimeMinutes`. Repeatable. |
| `--nounixsocket` | — | off | Do not listen on the Unix domain socket. |
| `--unixSocketPrefix DIR` | — | `/tmp` | Directory of the Unix domain socket, `mongodb-<port>.sock`. |
| `--filePermissions MODE` | — | `0700` | The socket file's mode, octal with a leading `0` as `mongod` reads it. |
| `--version` | — | | Print the version and exit. |
| `-h`, `--help` | — | | Print the usage and exit. |

### Logging

| Flag | TOML key | Default | Meaning |
|---|---|---|---|
| `--log-level LEVEL` | `[server] log_level` | `INFO` | `DEBUG`, `INFO`, `WARNING` or `ERROR`. |
| `--logpath FILE` | — | standard error | Write the log to `FILE`. An existing file is renamed `FILE.<UTC time>` unless `--logappend` is given; the `logRotate` command renames it the same way. |
| `--logappend` | — | off | Add to an existing `--logpath` file. |

### Storage

| Flag | TOML key | Default | Meaning |
|---|---|---|---|
| `--cache-size SIZE` | `[storage] cache_size` | `mongod`'s (see [Sizing](#sizing--cache_size)) | WiredTiger cache: `256M`, `1G`, `8G`. |
| `--session-max N` | `[storage] session_max` | `1000` | WiredTiger session cap, about one per client connection. |
| `--sync-on-commit` | `[storage] sync_on_commit` | off | Sync the journal on every commit. See [Durability](#durability--sync_on_commit). |
| `--log-file-max SIZE` | `[storage] log_file_max` | `128MB` | Size of one WiredTiger log file (at most `2GB`). A log file is allocated in full, so this is the disk an empty store takes. |
| `--block-compressor NAME`, `--wiredTigerCollectionBlockCompressor NAME` | `[storage] block_compressor` | `snappy` | Compressor for new collections: `snappy`, `zlib`, `zstd`, `none`, or (not on Windows, and not under `mongod`'s spelling) `lz4`. An existing collection keeps its own. |
| `--wiredTigerJournalCompressor NAME` | — | `snappy` | The journal's compressor: `none`, `snappy`, `zlib` or `zstd`. |
| `--wiredTigerIndexPrefixCompression BOOL` | — | `true` | Prefix compression for new indexes. |
| `--write-tickets N` | `[storage] write_tickets` | `mongod`'s throughput probing | Fix the write ticket pool's size (`storageEngineConcurrentWriteTransactions`). |
| `--checkpoint-seconds N` | `[storage] checkpoint_seconds` | `60` | Seconds between checkpoints. A checkpoint is what trims the log, and under `--data-nonlogged` what makes the data durable. |
| `--data-nonlogged` | `[storage] data_nonlogged` | on | `mongod`'s layout: only the oplog is journaled, and data tables are recovered by replaying it. Keeps the history a snapshot read at a past time needs. Fixed when a store is created. |
| `--data-logged` | `[storage] data_nonlogged = false` | off | Journal the data tables too. A snapshot read at a past time (`atClusterTime`) is then refused (246). |
| `--oplog-nonlogged` | `[storage] oplog_nonlogged` | off | Do not journal the oplog (its tables are made `log=(enabled=false)`, so it is durable at checkpoints only); a crash can lose its tail. Only with `--data-logged`: on the default data tables the data is recovered from the oplog, so the server refuses it there (a crash would lose every write since the last checkpoint). For measurement. |
| — | `[storage] ttl_sweep_seconds` | `60.0` | How often TTL-indexed documents are expired. At run time, `setParameter ttlMonitorSleepSecs`. |
| `--repair` | — | | Repair the store and exit: verify every table, salvage one that fails, rebuild its indexes, as `mongod --repair` does. Exits 0 when done, 100 on failure. |

### Oplog

| Flag | TOML key | Default | Meaning |
|---|---|---|---|
| `--oplog-size-mb N` | `[oplog] size_mb` | 192 on macOS; elsewhere 5% of the free disk, from 990 to 51200 | A new store's oplog size in megabytes (`mongod`'s `--oplogSize`). The oplog is held to it in bytes, truncated oldest whole entries first and never past the stable checkpoint. `replSetResizeOplog` changes it later; an existing store keeps the size it has. |
| `--oplogMinRetentionHours H` | `[oplog] min_retention_hours` | `0` (off) | Hours of oplog kept whatever its size (`mongod`'s flag). Fractions allowed. The oplog has no age limit beyond it. |
| `--noop-heartbeat-seconds S` | `[oplog] noop_heartbeat_seconds` | `0` (off) | Write a periodic no-op so cluster time advances while idle (`mongod` uses 10). |
| `--oplog-archive-dir DIR` | — | off | Archive pruned oplog entries for [point-in-time recovery](recovery.md) beyond the live oplog. |

### TLS

| Flag | TOML key | Meaning |
|---|---|---|
| `--tls-cert-file PATH` | `[tls] cert_file` | PEM server certificate chain. |
| `--tls-key-file PATH` | `[tls] key_file` | Its PEM private key. |
| `--tls-ca-file PATH` | `[tls] ca_file` | CA bundle client certificates are verified against. |
| `--tls-require-client-cert` | `[tls] require_client_cert` | Refuse a client with no valid certificate. Needs `--tls-ca-file`. |

### Admin console

| Flag | TOML key | Default | Meaning |
|---|---|---|---|
| `--admin-port PORT` | `[admin] port` | off | Serve the admin console, a web page for browsing the server's databases, collections and documents, on this port. `0` takes a free port. With it the server prints, after its `listening on` line, `admin console on http://ADDR:PORT/?t=TOKEN`: the address that opens the console. The token is made anew at each start, and nothing but `/healthz` and the page's static files is served without it. |
| `--admin-bind ADDR` | `[admin] bind` | `127.0.0.1` | The address the console binds. The console is plain HTTP, so on any other address its token and everything it shows cross the network unencrypted; the server warns at startup. No effect without a port. |

On a server started with `--auth` the token only opens the port. The
console then asks for a database user, a password and the user's
authentication database, and the server checks them as it checks a
driver's (SCRAM-SHA-256). Each page of that browser session runs as that
user, through the server's own access control: it shows the databases the
user may list, and a page the user's roles do not allow shows the server's
refusal (status 403). The console keeps no password. A session ends when
you log out, after 30 minutes without use, or when the server stops; at
most 64 are held at once, and the one used longest ago makes room for a
new login. After three failed logins from one address the next is made to
wait, from one second up to thirty. The first user is still created by a
client on the server's own machine (`mongosh`, a driver), as on `mongod`:
the console has no way around access control, so it cannot create one.

Without `--auth` there is no login, and the console may do what any client
of such a server may.

A request that changes something (every write a page makes, a query, and
logging in and out) must carry the token in the `X-Admin-Token` header or
in the form's own hidden field; the cookie alone is refused, so another
site's page in the same browser cannot make one.

[Admin console](admin.md) describes the pages, the token and what the
console deliberately does not do.

### Windows service

`--install`, `--remove`, `--reinstall`, `--serviceName`,
`--serviceDisplayName`, `--serviceDescription`, `--serviceUser` and
`--servicePassword` register the server with the Service Control Manager,
as `mongod`'s do: see [Production](production.md#windows-service).

## Starting and stopping

When it is ready to accept connections the server prints one line to
standard output, with the address it bound:

```text
secantusd-mdb listening on 127.0.0.1:27017
```

A program that starts the server should wait for this line; with
`--port 0` it is where the port is learned. The server runs until `SIGINT`
or `SIGTERM` (Ctrl+C; Ctrl+Break on Windows) or the `shutdown` command, and
closes WiredTiger cleanly. [Running the MongoDB server](running.md) covers
running it as a background service, the slow-operation log and the
`--standalone` persona.

| Exit code | Meaning |
|---|---|
| `0` | Clean stop; `--help`, `--version`; `--repair` done. |
| `1` | The server could not start: the port is in use, the data directory is locked by another server, or the store cannot be served. |
| `2` | A bad argument or a bad `secantusd.toml` (an unknown flag or key, a half-configured TLS pair). |
| `100` | `--repair` failed. |

## Environment variables

| Variable | Effect |
|---|---|
| `RUST_LOG` | Overrides `--log-level`, in the [`env_logger`](https://docs.rs/env_logger) syntax (`RUST_LOG=debug`). |
| `SECANTUS_CHECKPOINT_SECONDS` | The default for `--checkpoint-seconds`. |
| `SECANTUS_OPLOG_NONLOGGED` | The default for `--oplog-nonlogged`. |

A flag or a `secantusd.toml` key wins over a variable.
