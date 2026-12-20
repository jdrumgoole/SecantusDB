# Authentication

SecantusDB implements **SCRAM-SHA-256**, MongoDB's default authentication
mechanism since 4.0, end-to-end on the wire. The same `MongoClient(uri,
username=, password=)` calls you'd point at a real `mongod` work against
SecantusDB unchanged.

Authentication covers `saslStart` / `saslContinue` plus the full user
admin command set (`createUser` / `updateUser` / `dropUser` / `usersInfo` /
`dropAllUsersFromDatabase`) and the per-connection state machine.
**Authorization (RBAC) is enforced too**: with `--auth` on, every command an
authenticated principal issues is checked against its role bindings — see
[Authorization](#authorization-rbac) below.

```{note}
This page is about `secantusd-mdb`. The PostgreSQL server's logins
(`pg_hba.conf`, SCRAM passwords, client certificates) are in
[The PostgreSQL server](postgres-server.md#users-and-passwords).
```

## Off by default

Auth is opt-in. A vanilla `secantusd-mdb` daemon accepts commands from any
connection — same as running `mongod` without `--auth`.

```bash
secantusd-mdb --port 27117          # no auth required
```

## Turning auth on

Two equivalent switches:

- CLI flag: `secantusd-mdb --auth` (or `auth = true` under `[server]` in
  `secantusd.toml`)
- Rust library: `secantus_mdb::Server::builder().auth(true)`
  ([Embedded in your application](embedded.md))

(The `secantusdb.MongoServer` launcher has no authentication option, so to
run an authenticated server from Python, start `secantusd-mdb --auth`
yourself: see [Python launcher API](launcher-api.md#what-the-servers-are-started-with).)

With auth on, only the handshake and the SCRAM exchange run on an
unauthenticated connection. Everything else (`find`, `insert`,
`listDatabases`, ...) returns `Unauthorized` (code 13) until the client
completes a `saslStart` / `saslContinue` round-trip.

```bash
secantusd-mdb --auth --port 27117
```

## Provisioning users

Use `createUser` from any connected client. The plaintext password is
hashed (PBKDF2-HMAC-SHA-256, 15000 iterations) and discarded; only the
SCRAM `storedKey` and `serverKey` are persisted.

```python
from pymongo import MongoClient

# Connect once (no auth required to call createUser when --auth is off).
admin = MongoClient("mongodb://127.0.0.1:27117/").admin
admin.command(
    {
        "createUser": "alice",
        "pwd": "hunter2",
        "roles": [{"role": "readWrite", "db": "mydb"}],
    }
)
```

Then connect with credentials. Pymongo handles the SCRAM round-trip:

```python
client = MongoClient(
    "mongodb://127.0.0.1:27117/",
    username="alice",
    password="hunter2",
    authSource="admin",
    authMechanism="SCRAM-SHA-256",
)
client["mydb"]["users"].insert_one({"_id": 1, "name": "Alice"})
```

Or as a single URI:

```
mongodb://alice:hunter2@127.0.0.1:27117/?authSource=admin&authMechanism=SCRAM-SHA-256
```

`mongosh`, `mongodump`, and other tooling work the same way.

## Bootstrap pattern

The chicken-and-egg problem: with `--auth` on you can't `createUser`
without already being authenticated. There are two ways out:

1. **The localhost exception** — as on `mongod`, while the server has no
   users at all, a connection from a loopback address may run `createUser`
   on the `admin` database to create the first one. Once any user exists the
   exception is closed for the rest of the server's life.
2. **Provision first, lock down second** — start without `--auth`, run
   `createUser`, restart with `--auth`. The on-disk store keeps the
   user record across restarts.

```python
from pymongo import MongoClient

# secantusd-mdb --auth, no users yet: this works from loopback only.
MongoClient("mongodb://127.0.0.1:27117/").admin.command(
    {
        "createUser": "root",
        "pwd": "secret",
        "roles": [{"role": "root", "db": "admin"}],
    }
)
```

## Inspecting state

`usersInfo` returns provisioned users (without credentials by default).
`connectionStatus` returns who's authenticated on the current connection.

```python
admin.command({"usersInfo": 1})                                # all users in this db
admin.command({"usersInfo": "alice"})                          # one
admin.command({"usersInfo": "alice", "showCredentials": True}) # include hashes
admin.command("connectionStatus")                              # auth state
```

## Authorization (RBAC)

With `--auth` on, every command from an authenticated connection is checked
against the connection's effective privileges, which are the union of every
role it holds and every role those inherit; a miss returns `Unauthorized`
(code 13) with mongod's `not authorized on <db> to execute command` message.
With auth off (the default) no privilege checks run.

The check is mongod's:

- **Resources match by mongod's rules.** A privilege on one collection
  covers that collection only.
- **Every command needs the actions mongod asks for, and its arguments
  count.** An upsert also needs `insert`. A pipeline needs what each stage
  needs. `explain` needs what it explains. `bulkWrite` is checked one
  operation at a time.
- **A command the server cannot check is refused.**
- **A cursor belongs to the user that opened it.** Another user cannot read
  from it or kill it.
- **Two listings are filtered rather than refused.** `listDatabases` lists
  only the databases a user has a privilege on. `listCollections` with
  `authorizedCollections: true` lists only the collections a user can
  reach.

Built-in roles mirror mongod's: `read`, `readWrite`, `dbAdmin`, `userAdmin`,
`dbOwner`, `readAnyDatabase`, `readWriteAnyDatabase`, `dbAdminAnyDatabase`,
`userAdminAnyDatabase`, `clusterMonitor`, `clusterAdmin`, `backup`,
`restore`, `root`.

Custom roles are supported through the standard command set —
`createRole` / `updateRole` / `dropRole` / `dropAllRolesFromDatabase` /
`rolesInfo`, plus the grant/revoke quartet (`grantRolesToUser` /
`revokeRolesFromUser` / `grantPrivilegesToRole` / `revokePrivilegesFromRole` /
`grantRolesToRole` / `revokeRolesFromRole`). Role documents nest (a role can
inherit other roles); resolution walks the closure.

```python
admin.command(
    {
        "createRole": "metricsReader",
        "privileges": [
            {"resource": {"db": "metrics", "collection": ""}, "actions": ["find"]}
        ],
        "roles": [],
    }
)
admin.command({"grantRolesToUser": "alice", "roles": [{"role": "metricsReader", "db": "admin"}]})
```

The server's own commands have no mongod rule, so the server sets one:

| command | privilege it needs |
| --- | --- |
| `backupArchive`, `archiveBaseSnapshot` | the cluster privilege `readBackupFile` |
| `restoreArchive` | `applyOps` |
| `pruneOplog` | `replSetResizeOplog` |
| `pruneTtl` | `compact` |

(These are the `secantusAdmin.*` commands of
[Backup & point-in-time recovery](recovery.md).)

## MONGODB-X509 — cert-as-username auth

When the daemon is configured with mTLS (`[tls] cert_file` + `key_file`
+ `ca_file` — see [Configuration](configuration.md)), the
**MONGODB-X509** mechanism lets clients authenticate by presenting an
X.509 cert whose subject DN is registered as a username — no SCRAM
challenge / response, no password to manage.

The flow:

1. Client presents its cert during the TLS handshake; SecantusDB
   verifies the cert chains back to the configured `[tls] ca_file`.
2. Server reads the cert's subject DN (RFC 4514 string form,
   e.g. `CN=alice,OU=Eng,O=Acme,C=US`) and stores it on the
   connection.
3. Client sends `{authenticate: 1, mechanism: "MONGODB-X509",
   user: <DN>}` (the legacy command path pymongo / Java / Go / Node
   all use for X509). The server matches the cert DN against the
   user record and the optional `user` field; mismatch is an
   authentication failure.
4. User record must have `MONGODB-X509` in its `mechanisms` array.

### Provisioning an X509 user

```python
# Connect to the bootstrap server (no auth yet, mTLS optional).
admin = MongoClient("mongodb://127.0.0.1:27017").get_database("$external")

# The username MUST equal the cert's subject DN, exactly as the
# server will see it (RFC 4514 string, most-specific first).
admin.command(
    "createUser",
    "CN=alice,OU=Eng,O=Acme,C=US",
    roles=[{"role": "root", "db": "admin"}],
    mechanisms=["MONGODB-X509"],
    # No pwd — X509 has no password
)
```

Convention: X509 users live on the `$external` virtual auth db (no
real collections), matching mongod. SecantusDB also accepts users
created on `admin` as a fallback so operators with simpler setups
aren't forced into `$external`.

### Connecting

```
mongodb://server:27017/?
  tls=true
  &tlsCAFile=/path/to/ca.pem
  &tlsCertificateKeyFile=/path/to/alice-cert+key.pem
  &authMechanism=MONGODB-X509
  &authSource=$external
```

The `tlsCertificateKeyFile` is the concatenation of the cert chain and
the private key in one PEM file (pymongo's expected format).

### Combining X509 and SCRAM on one user

A user record can carry both mechanisms simultaneously — useful when
migrating from password auth to cert auth, or when some clients
predate cert support. Just include both in `mechanisms`:

```python
admin.command(
    "createUser",
    "CN=alice,OU=Eng,O=Acme,C=US",
    pwd="hunter2",  # required for SCRAM
    roles=[{"role": "root", "db": "admin"}],
    mechanisms=["SCRAM-SHA-256", "MONGODB-X509"],
)
```

The client picks the mechanism per connection — drivers pick the
strongest the server advertises in `saslSupportedMechs`.

## Driver compatibility

Anything that speaks `SCRAM-SHA-256` or `MONGODB-X509` over the
standard MongoDB wire protocol works. Verified end-to-end:

- `pymongo` (sync and `motor`)
- `mongo-go-driver` (Go) — also covers `mongodump` / `mongorestore` /
  `mongosh`, which embed the Go driver
- `mongosh` direct connection
- `mongo-java-driver`, `mongo-node-driver`, `mongo-ruby-driver` (the
  same SCRAM / X509 wire flow they use against real mongod)

`createUser` makes `SCRAM-SHA-1` credentials for every user alongside
`SCRAM-SHA-256`, as `mongod` 8.2 does, so a legacy client that pins to
`SCRAM-SHA-1` connects. Pass `mechanisms=["SCRAM-SHA-256"]` to `createUser`
to make a user without them.

## What's not here yet

- **LDAP / Kerberos / GSSAPI / PLAIN / MONGODB-AWS / MONGODB-OIDC** —
  alternative external auth mechanisms. SCRAM and X509 cover the
  majority case; the others would each be a separate slice.
- **Internal cluster auth (keyfile / x509)** — only meaningful with
  replica sets / sharding, both out of scope.

These are recorded as out of scope in `tasks/backlog-rust-mongodb.md` (section 3.1).
