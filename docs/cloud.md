# A database for every application

`secantusd-cloud` serves very many databases from one host. Each application,
customer or AI agent gets a MongoDB or PostgreSQL database of its own. One that
nobody is using has no process and takes no memory of its own: it is bytes in
object storage. An ordinary driver with an ordinary connection string wakes it.

It is not released yet: build it from source on Linux. It is newer than the two
servers it runs, so keep other copies of what you put in it.

## Start it

```sh
cd crates
cargo build --release -p secantus-cloud
for engine in mdb pg; do
  (cd secantus-cloud-worker &&
   cargo build --release --no-default-features --features $engine)
done
cp secantus-cloud-worker/target/release/secantus-cloud-worker-* target/release/

openssl rand -hex 32 > api-token
target/release/secantusd-cloud --data-dir data \
    --store file:///srv/databases --api-token-file api-token
```

`--store` names where the databases live. `s3://bucket/prefix` is Amazon S3 or
a service that speaks its protocol, with the address and the keys taken from
the variables every S3 tool reads (`AWS_ENDPOINT_URL`, `AWS_REGION`,
`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`). The service must support
`If-None-Match` on a `PUT`: it is what stops a second writer.

`secantusd-cloud --help` lists every option.

## Create, branch and delete

Everything is one HTTP API, with the token as its bearer:

| request | what it does |
| --- | --- |
| `POST /v1/databases` `{"engine": "mongodb", "name": "shop"}` | creates a database (`mongodb` or `postgresql`), and answers its connection string once |
| `GET /v1/databases` | lists them, in pages (`limit`, `after`) |
| `GET /v1/databases/{id}` | what it is doing, its connections and its last error |
| `POST /v1/databases/{id}/branches` `{"at": "2026-12-28T21:00:00Z"}` | a new database that starts as this one is, or as it was then |
| `POST /v1/databases/{id}/password` | a new password in place of the old one, and the connection string with it |
| `POST /v1/databases/{id}/sleep` | puts it to sleep now |
| `DELETE /v1/databases/{id}` | deletes it, even if nobody waits for the answer; its branches go first |
| `GET /v1/stats` | how many are awake, how long wakes take, what failed |

A branch copies nothing, so it takes as long for a large database as for a
small one. It can start at any moment of the last day, or of as many days as
`--keep-history-days` says. Every state the database was in stays in the store
until then, so one that changes a lot costs more the longer its history is kept.

## Sleeping and waking

A database sleeps after a minute without a request (`--idle-seconds`), unless a
cursor or a transaction is open in it. A MongoDB client stays connected while
its database sleeps, and its next operation wakes it. A PostgreSQL connection
belongs to one server process, so it is closed when the database sleeps, as
any PostgreSQL server closes one at a shutdown; a connection pool opens
another. An `idle in transaction` connection keeps its database awake.

At most `--max-awake` databases are awake at once. When one more is wanted, the
one used longest ago is put to sleep.

## What is kept when something fails

A write is acknowledged once it is in the store. Killing a database's process,
the server or the whole host loses none that was. To replace a host, start
`secantusd-cloud` on another with the same `--store` and an empty `--data-dir`:
it serves every database there at once, and lists them all once `/v1/stats`
says `"complete": true`. The one it replaces notices and stops.

A store that takes no writes for 30 seconds ends the databases that were
writing to it: their clients get an error for what was not acknowledged, and
the next connection opens each again from what the store holds.

With object storage that means tens of milliseconds for each commit on one
connection. Concurrent commits share a wait. Log keepers, below, make it less.

## Faster commits: log keepers

A log keeper is a small server that writes every commit it is sent to its own disk.
With three of them a commit is acknowledged once two have it, which takes a
network round trip and a disk write instead of a request to object storage. The
store gets the commits a little later, many in one object, so a busy database also
makes far fewer requests there.

Run each keeper on a host of its own, with the same secret. A keeper serves one
store: three keepers for each server, not three for several. A server refuses
keepers that have the log of another store.

```sh
openssl rand -hex 32 > keeper-token
secantusd-cloud keeper --data-dir keeper --token-file keeper-token \
    --listen 10.0.0.11:7070
```

and name all three to the server:

```sh
secantusd-cloud ... --log-keeper 10.0.0.11:7070 --log-keeper 10.0.0.12:7070 \
    --log-keeper 10.0.0.13:7070 --log-keeper-token-file keeper-token
```

The keepers hold your databases' data. The token stops anybody else from asking
for it, and on a network you do not trust alone, use TLS as well: give each keeper
`--tls-cert-file` and `--tls-key-file`, and the server `--log-keeper-ca` with the
authority that signed them. Databases' own processes never reach a keeper.

| what is lost | what happens |
| --- | --- |
| one keeper | nothing waits. When it is back it is sent what it missed |
| two of three | writes wait, and fail after 30 seconds; reads go on. Nothing is acknowledged on fewer than two |
| the server, with its disk | start another with the same store and the same keepers: nothing acknowledged is missing |
| the store, for a while | writes go on until 32 MB of one database, or 512 MB in all, wait for it |
| a keeper's disk | start it with an empty directory, then restart the server, which takes it in |
| all the keepers' disks | the commits the store did not have yet, about the last two seconds (`--log-upload-seconds`). The server does not start by itself after that |

Never copy a keeper's directory or put one back from a backup: it would claim to
hold what it does not. A keeper that finds its disk damaged says so and does not
start; give it an empty directory.

To stop using keepers, stop the server normally, so that everything is in the
store, and start it without the option. After a crash it refuses to start without
them, because they may hold the last writes.

`GET /v1/stats` says under `log` how many keepers are connected and how much
waits for the store.

## Neighbours

Each awake database is a process that can reach its own data and nothing else:
no other file, no network, no program, and none of root's powers if the server
runs as root. It never sees the store's keys. What one
may take of the host is bounded:

| option | default |
| --- | --- |
| `--worker-memory-mb` | 1024; a statement that needs more gets an error (`53200` or `ExceededMemoryLimit`) |
| `--worker-processors` | as many as are free, and its share when others want them |
| `--worker-disk-mb` | 4096 of this server's disk, for its cache and what it sorts there; a MongoDB operation that would pass it gets an error (`OutOfDiskSpace`) |
| `--max-connections` | 500 logged in at once |
| `--cache-mb` | 256 of storage engine cache |

The memory and processor bounds need Linux control groups that the server may
write to: run it as root, or under systemd with `Delegate=yes`. Without them
only memory is bounded.

`--max-awake` (256) is how many databases may be awake at once. One that nobody
is using, with a small database that was just written, holds about 16 MB of the
host's memory for PostgreSQL and 11 MB for MongoDB, and what it reads and
writes comes on top, up to its cache. Each also runs 25 to 35 threads: past some
900 awake, raise `kernel.pid_max`, which many hosts leave at 32768.

There is one user of each database, its owner. Users and roles made inside a
database do not log in through `secantusd-cloud`.
