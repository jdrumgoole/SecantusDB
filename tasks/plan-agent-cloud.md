# Plan: a cloud that gives every app or agent its own database

Started 2026-12-28 on `claude/big-bets-wjtskl`. One host serves very many
MongoDB and PostgreSQL databases. A database nobody is using has no process and
holds nothing on the host's disk that cannot be evicted; its cost is its bytes
in object storage. A normal client with a normal connection string wakes it.
Any database branches at its current or a past moment without copying data. A
lost host loses no acknowledged write.

## What it has to measure up to

| measure | target |
| --- | --- |
| first packet to first correct answer, database asleep, files cached on the host | under 50 ms at the median, 99th percentile reported beside it |
| the same with nothing cached (object storage only) | reported separately |
| memory and storage for 1,000 sleeping databases | no memory per database; storage in proportion to bytes written |
| branch time at 1 MB, 1 GB, 1 TB | does not grow with size |
| acknowledged writes lost when hosts are killed at random | 0 |
| one database reading, slowing or stopping another | does not happen |

Compared with one `secantusd-*` process per database, and with a real `mongod`
and PostgreSQL started on demand.

## The parts

1. **`crates/secantus-volume`**: a log-structured volume over object storage
   (the design is LSVD's, FAST '22). Every file write WiredTiger makes is a
   record in one ordered stream. `sync` makes the stream so far durable as one
   immutable segment object, `<volume>/seg/<n>`, created with a conditional put
   (`If-None-Match: *`), so two writers can never both own segment `n`: the
   loser is fenced and stops. A crash therefore always leaves a prefix of the
   writes, which is stronger than what WiredTiger asks of a disk. An index
   (file, range -> segment, offset) is saved every so often as a small root
   object plus fixed-range leaves that load on demand, so opening a volume does
   not read an amount that grows with its size. **A branch is a new volume whose
   first record names a parent and a segment number**; it copies nothing and
   needs nothing from the parent's server.
2. **`secantus-wt`** gains `Connection::open_on(fs, ..)`: WiredTiger's own
   `WT_FILE_SYSTEM` interface, set through an early-load extension. The vendored
   WiredTiger is not touched. `secantus-storage` takes the file system in
   `StorageOptions`. Both servers sit on this one layer, so both get it.
3. **Workers**: one process per awake database, holding one volume. Spawned
   ahead of need and idle until told which database to be, so a wake pays for
   opening a store and not for starting a program. Process isolation is the
   tenant boundary: own uid, memory and CPU limits, no network.
4. **`crates/secantus-cloud`** (`secantusd-cloud`): the gateway. Speaks both
   wire protocols far enough to know which database a connection wants and to
   authenticate it, wakes that database, then relays. Answers MongoDB monitoring
   (`hello`, `ping`) itself, and keeps idle MongoDB client connections open while
   the database behind them sleeps, so a connected but idle driver neither keeps
   a database awake nor sees an error. An HTTP control API creates, lists,
   branches and deletes databases.

## Contract between the gateway and a worker

The gateway starts `secantus-cloud-worker-mdb` / `-pg` with a Unix stream socket
as fd 3, in a directory only the two can read, and exchanges one JSON object
per line:

    -> {"op":"open","database":"<id>","store":"unix:///.../s.sock",
        "volume":"<id>","cache_dir":"/...","listen":"/.../w.sock","cache_mb":256,"memory_mb":1024,
        "disk_mb":4096,
        "head":n}                       head: where the volume ends, if known
    <- {"ok":true,"ms":12.3}            the socket is listening
    -> {"op":"status"}
    <- {"ok":true,"cursors":n,"transactions":n,"pid":n}
    -> {"op":"copy","dir":"/..."}       with descriptors: see below
    <- {"ok":true}
    -> {"op":"sleep"}
    <- {"ok":true,"head":n}             store closed cleanly, all of it durable; exits 0
    <- {"ok":false,"error":"...","fenced":bool}

`status` is also asked once before `open`, to learn that a worker has finished
starting: any answer will do, `ok: false` too. A worker answers it only once it
has done everything that does not depend on which database it will be given
(`secantus_mdb::prepare`, `secantus_pg::prepare`): it has served a small store of
its own and removed it, and learned from the host what it will not be able to
ask once confined, such as the host's locales. It must come out of that with one
thread, or it refuses to confine itself.

**All but the first of an engine's workers are copies.** Getting ready takes most
of a second of processor time and, for PostgreSQL, 170 MB, so the gateway has it
done once per engine, by a worker it never gives a database. `copy` makes another
from it by `fork`, in about a millisecond; the two share memory until either
writes to it. With the request come the copy's own control socket and the
`cgroup.procs` files by which it enters its control group. Forked twice, the copy
is the gateway's child (a `PR_SET_CHILD_SUBREAPER`), which waits for it as for one
it started. It must not share what identifies a process: `just_forked` in both
servers draws new `ObjectId` values and process ids. A worker with a database
can start no process at all (seccomp).

A worker binds `listen` before it opens the
store, so a client connected early waits instead of being refused. A database sleeps only when a
`status` says 0 cursors and 0 transactions and nothing has arrived since, so
both counts must include whatever a client could come back for on another
connection. `cache_mb` is a ceiling, by default mongod's own least, 256. For
PostgreSQL, which has no limit on what one transaction writes, the cache grows for
one that needs it and is given back when it ends. It takes about 2 KB a row and
four times its data, and one that would take more than `memory_mb` less 192 is
refused.

EOF on the control socket means the gateway died, and the store it served with
it: the worker exits at once, having acknowledged nothing that is not durable.
The worker accepts every connection on its Unix socket as the database's
owner; the gateway has already authenticated it.

**A worker is treated as code its tenant may control.** It never sees the object
store's credentials: `store` is a socket on which the gateway serves that one
volume (append its own segments and indexes, read itself and what it branched
from, delete nothing). Before opening it the worker gives up every other file
(Landlock), every network, starting programs, and signalling or tracing other
processes (seccomp): `crates/secantus-cloud-worker/src/sandbox.rs`. Each runs in
a control group of its own (`crates/secantus-cloud/src/limits.rs`): at most
`--worker-memory-mb`, one database's share of the processor however many
threads it runs, and at most `--worker-processors` if that is given. The gateway needs
control groups given to it (root, or `Delegate=yes`); without them memory alone
is bounded. Past its memory limit the kernel ends a worker and every connection
to it, so a worker looks at its own size as it runs
(`crates/secantus-core/src/process_memory.rs`) and refuses the statement that
would pass it, 96 MB before. One local file of its may hold `disk_mb` at most,
and the gateway stops one whose files hold more between them. `--max-connections` bounds how many connections are logged in to one
database. A worker started by root gives up every capability first. Not done
yet: a user of its own for each.

**An awake database that nobody uses should cost its memory and nothing else.**
Its background threads sleep until their next run instead of looking at a flag
(`changelog.d/idle-server-sleeps.md`), and mongod's once-a-second diagnostic
sample is off in the cloud's workers.

Its memory is what it has written, 12 MB for PostgreSQL and 8 MB for MongoDB with
a small database that was read (2026-12-31, the control group's own count; 54 and
56 before), 16 and 11 once it was written. Nearly all of it is one heap: the
pages of the prepared worker it changed, and what WiredTiger keeps for each open
table and session.
Three things keep it there. A worker takes no 2 MB pages
(`PR_SET_THP_DISABLE`): the allocator asks for them, and WiredTiger's log
buffers alone were 32 MB of every database for the few hundred bytes a commit
writes in each. A large zeroed block C asks for is given back to the kernel
rather than written (`allocator.rs`). And MongoDB's spill engine, a second
WiredTiger, is opened by the first operation that spills (`spill_at_start`).

**What a wake need not do again, it does not.** A clean close leaves a marker
which the next open trusts only if nothing has written the store since. With it
PostgreSQL's worker takes its index pages and statistics as they were saved,
and does not look for what a killed session left; the storage does not compare
its catalogue with its registry. After a crash, or a close by another version,
everything is checked and rebuilt as before. A thing that is the same for every
database (the built-in catalogues) is made once, in the worker that is copied.

## One gateway to a store

The store holds the authoritative copy of every database's record, so a gateway
that starts with an empty catalogue learns them all from it: that is how a lost
host is replaced. It serves at once: a database it does not know yet it looks
up in the store when somebody asks for it, while it reads the others behind
that (a million in two minutes on a busy 4-core machine). Until it knows them
all, `/v1/stats` says `"complete": false`, a list may be short, and a delete is
answered 503, because a branch not known yet could need what it deletes. A
gateway that is stopped before it is done goes on when it starts again. Two at once cannot lose or mix writes, because a volume's
segments are created and never replaced, so the second writer is fenced. The
gateway that is replaced sees it within 5 seconds and stops; until then it may
answer reads of what was asleep there from before the move.

## History

A branch can be made at any moment kept. `Volume::rewrite` copies what is still
current out of thinly used segments as the database goes to sleep, and every
512 segments while it stays awake. `secantus_volume::clean` deletes what only
moments older than `--keep-history-days` and no branch need. The gateway's
catalogue says when each database that was woken has history to give up, awake
or asleep, and it is looked at again until nothing but the last moment is left.

A segment's data is kept in frames of up to 128 KB, compressed with zstd. A
write lies in one frame whole, a frame is what one read fetches, and the host's
cache keeps it unpacked, so waking from the cache unpacks nothing.

## Naming a database in a connection

In order: the TLS server name (`<database>.<domain>`); then the user name
`<user>.<database>`; then, for PostgreSQL, a startup option `database=<id>`.
A user name that names another database than the host does is refused as a
wrong password is. The gateway knows one user of each database, its owner
`app`; a role or user made inside a database cannot log in.

## Opening after a crash, and opening a branch

A branch of a database in use, and one whose host was lost, open as after a
crash. Nothing of that may grow with the database. The log to replay is bounded:
a checkpoint is asked for after 32 MB of it. A collection's sizes are not
counted again: each transaction writes what it moved as a row of its own in
`secantus_kept_sizes`, in the same commit, and a thread adds the rows up
(`crates/secantus-storage/src/kept_sizes.rs`). First answer from a new branch of
a 1 GB database with nothing cached: 11.5 s before this, 0.64 s after, on a busy
4-core machine with a directory as the store.

## Durability

A worker opens WiredTiger with `transaction_sync=(enabled=true,method=fsync)`,
so every commit waits for its log record's `sync`, and `sync` returns once the
segment is in the store. The sync of a table's file at a checkpoint returns at
once: the stream's order already puts it before whatever refers to it. A value
taken from a sequence inside a transaction does not wait on its own: the
transaction's commit comes after it in the log, so an insert into a table with a
`serial` key waits once. Concurrent commits share one segment. Object storage
takes tens of milliseconds a put, so commits per second on one connection are
bounded by it; the second durability mode (a quorum of log keepers that answer
in about a millisecond and upload behind) comes after the first is measured.

## Decisions for Joe

- CLAUDE.md says one session works on one Rust server. This plan touches both
  through the shared storage layer; the servers' own crates change only where
  they open a store.
- A cloud account with a spending limit: real object-storage latency and cost
  have to be measured on it.
