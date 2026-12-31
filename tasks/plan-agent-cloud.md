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
bounded by it. The second mode, below, is for that.

## Log keepers

With `--log-keeper HOST:PORT` given three times or more, a commit is durable
once a majority of keepers have its segment on their disks (`fsync`). The
gateway puts segments in the store behind that, several in one object. A worker
knows nothing of it: the store its socket leads to does it
(`crates/secantus-cloud/src/keepers/`). Without the option no request to the
store differs from before, but for one listing at the start.

**Terms.** `N` keepers, each with an identity drawn when its disk was first
used; `M`, a majority of them. A *ballot* is `(round, random id)`, ordered; one
gateway process has one, and every request carries it. A keeper keeps on disk
the highest ballot it has seen (its *promise*) and refuses any lower. It has the
log of one *store*, known by an id that is drawn into `log/store` before any
keeper hears of it; the first promise says which. For one
volume it keeps `(ballot, base, the segments base+1..end)`: everything up to
`base` is in the store. This is Viewstamped Replication with the gateway as the
only proposer (Neon's safekeepers and Raft choose the same way): the log of the
highest `(ballot, end)` in any majority holds every segment that was acknowledged.

| request | what a keeper does, after refusing a lower ballot |
| --- | --- |
| `look` | answers the highest ballot it has seen, and whose log it has. Whoever has a lower one learns from this that it was replaced |
| `promise` | takes the ballot, answers `(ballot, base, end)` of every volume it holds. From a gateway of another store it takes nothing, and says whose log it has |
| `fetch v` | its segments of `v` |
| `start v, base, segments` | replaces what it has of `v`, in one record, whole or not at all. At its own ballot one that ends no later than what is there changes nothing |
| `append v, base, n` | takes `n` if it has `v` at this ballot and ends at `n-1`, or if nothing it lacks is above `base`; else says so, and is sent a `start` |
| `trim v, n` | `base` becomes `n` |
| `forget v` | drops `v` if it holds no segment of it |

**A commit.** The gateway sends segment `n` of `v` only when `n-1` is
committed, so at most one segment of a volume is ever in doubt. `n` is committed,
and answered, once `M` keepers have it at the gateway's ballot. A keeper that
missed something gets it before anything it holds counts, since it ends at `n`
only if it has all before it that the store has not.

**A new gateway**, before it serves:

1. reads the newest `log/<place>` of the store, which names the `N`;
2. takes a round above every one the keepers have seen, and above the `from`
   that object names, and gets `M` promises.
   From here the gateway before it can commit nothing: any `M` has one that
   refuses it;
3. creates `log/<place+1>`, conditionally. If somebody has, it begins anew.

It does nothing to the log or the store before step 3, so all that ever did
something are one chain, each with a majority that refuses those before it. The
objects of `log/` stay for ever, one small one for each start: a place that was
free again would be taken by one that looked before it was used. Each also says
its own *round*, and the next takes a higher one whichever keepers it has.

A keeper is known by its identity and never by its address. When a link finds
another behind an address than before, or one that another link had, what was known
of either is given up: two keepers that change places are not three that agree.

**Other keepers** (a disk was lost; five instead of three): with `M` of the
old ones, after step 3, everything goes to the store; then it creates
`log/<place+2>` naming the new ones, all of which must answer, and gets `M`
promises of theirs. That object also says *from* which round the log is on them,
the round of this gateway: a keeper may have been one of this store's before, been
left out while it was away, and still have a segment nobody acknowledged. What a
keeper holds of a round before `from` does not count. A majority of the old and one of the new need have no keeper
in common; the chain is what lets only one gateway do this.

What the promises listed are the only volumes that may have segments the store
lacks. Each is *settled* before anybody reads it, by request or in the background:
take the log with the highest `(ballot, end)` in a majority, `fetch` what
is above the store's last segment, `start` it at `M`. Only then is it uploaded or
served: what was seen on one keeper alone could otherwise be overtaken. A volume that is
opened for the first time by this gateway is started at `M` too when it has
nothing, so a segment nobody acknowledged, on a keeper that was away, cannot
appear after somebody has read the database without it.

The store may be further than any keeper says: the gateway before this one may have
written a volume's first segment there itself, and its request may arrive late.
Whoever looks the end up again and finds it further on goes on from there. And
before a writer is told that a segment is in the store already, or that its first
one is, a majority has to answer once more at the gateway's ballot (`confirm`): the
store alone does not say that no other gateway has taken over.

**Upload.** Per volume, in order, one object at a time, committed segments only:
after `--log-upload-seconds` (default 2), or 8 MB, or at once when somebody
needs it. One segment is `seg/<n>` as before; several are
`seg/<last>-<first>`, the segments whole and unchanged behind a table of their
lengths, so every one of them is still a moment to branch at. The first name at or
after `n` therefore holds `n`. Two gateways may upload the same segments, joined differently; what
they hold is the same, because it was committed. Then `trim`; and `forget` once all
`N` have trimmed, never sooner, so that "not held" and an old log cannot be found
side by side. While the keepers change the gateway has a link to some of the old
ones only, and nothing is forgotten. A keeper that was away as the others trimmed
is told when it is back, and again if it then says that it holds more: what was on its
way over a connection that broke can arrive after what was said over the next.

**What waits for the upload, and what does not.** An index is put in the store after the
segments it covers, so what the store has of a volume can always be opened by
itself. Going to sleep saves one, so a clean sleep leaves nothing behind; one that
wrote nothing leaves the rest to the upload. A branch, at any moment, waits for nothing: the
gateway reads the parent's segments from its memory until they are uploaded, and
a replacement from the keepers. `clean` deletes only what an index in the store
has made needless; an object goes when nothing in it is needed.

**Going from a gateway without keepers to one with, and back.** One without is
stopped by the store alone: it can create `seg/<n>` if nobody has. So the first
segment of a volume written with keepers goes to the store directly, behind a mark
`seg/z<place>-<n>-<writer>`: a gateway without keepers does not open a volume past
one, and the segment stops whoever has it open. Every segment names its writer, so
whoever sees segment `n` can tell whether it is the marked one or the other
gateway was quicker, and all who look are told the same; only after such a segment
do the keepers take any. `seg/z<place>d` says so for good, and a new volume gets it
as it is made. A gateway does not read a volume marked by one after it. One that
stops with everything uploaded adds `log/<place>-drained`, which says so. Without that after the
newest `log/`, a gateway started without the option refuses. With it, it takes the
next place itself, `log/<place+1>` that names no keepers, by the same conditional
create, and serves only then: one with keepers that starts at the same moment
takes the place or finds it taken, and never do both serve. Marks up to that place
mean nothing any more. A place without keepers counts as drained with everything in
the store, whatever is found on keepers later: what a log given up as lost still
held does not come back into what was written since.

After `-drained` the next gateway may have any keepers if all of them answer, or a
majority of the same ones. A volume whose marks are of before it and that has
segments on the keepers is uploaded first and then looked at again. From the moment
a gateway has found that everything is in the store until it has said so, or has
gone over to other keepers, it settles and uploads nothing more: a keeper that comes
back then may have a write that failed, and that must not arrive after the next
gateway has shown the volume without it.

**When something fails**

| what | what happens |
| --- | --- |
| a worker | its segment in doubt is settled before the next worker opens the volume |
| the gateway, or its host | 1-3, then each volume as it is asked for |
| a gateway believed dead goes on | refused by one of any `M`: it answers nothing more and stops; what it still uploads was committed |
| one keeper of three | nothing waits. Back, it answers `promise` with what it has and is started where it is behind |
| a keeper is killed between making a file and syncing its directory | the next start syncs the directories of its files, and the one above, before it answers. Old files go one at a time, each synced away before the next, so what a crash leaves has no gap |
| a torn tail | the last file is cut at the first record that is not whole. A record begins with, and is checksummed with, the keeper's identity, which nobody who chooses what is in a segment knows. Each says how much of the file was synced before it; one damaged below that is not a torn tail, and the keeper refuses to start |
| a keeper's sync fails | it stops. When it starts again it writes the last file's bytes anew before it syncs: the system may hold bytes that never got to the disk and say that they did |
| a keeper hangs with what a volume needs | another that has the same is asked after 2 s |
| connections that prove nothing | 64 at most; one more ends the oldest |
| a keeper's disk is replaced | it has another identity and does not count. The next start of the gateway takes it in, as above |
| no majority | a commit waits, and fails after 30 s as when the store takes no writes. Nothing is answered on fewer |
| the store takes no writes | commits go on until 32 MB of one volume or 512 MB in all wait for it, and then wait and fail likewise |
| every keeper is lost for good | what was not uploaded is lost, 2 s of writes when the store is well. A gateway does not start by itself then, since it cannot know; somebody who does puts an empty `log/<place>-drained` in the store |

A keeper takes requests from one who proves, over a nonce, that he has the shared token,
and proves the same; `--log-keeper-ca` adds TLS.

**Two that clean one volume, or delete and branch it.** What `clean` keeps is said by
`<volume>/kept/<segment>`, one name for each time, and the highest counts (the one
object `floor` of before is still read). One object that each wrote could go back.
`delete` puts the highest there is, looks for branches, and removes that name after
the volume's `meta`; a branch leaves its note, then looks at what is kept, then at
`meta`. So one of the two sees the other.

**Checked** by going through all orders, not by drawing some:

- `keepers/store/model.rs`: worlds of 1 to 5 keepers, 1 to 4 gateways and a store,
  in which any message, request, crash, loss, restart or pause may come next. What
  decides is the code itself (`quorum.rs`, `log.rs`, `Core`, `course`, `chain`,
  `JoinedStore`); what `Shared` does with threads and clocks is told again there,
  with the name of what it tells. Depth first, since only the worlds on the way
  are held whole; a world seen before is known by a digest of 128 bits in which
  keepers that differ in nothing are the same. Checked in each: everything
  acknowledged is in what any gateway serves, two that read are never told
  different things, a write nobody was told of does not appear once a gateway has
  served without it, the store holds a beginning of that, "drained" is true, and from
  there everything can still be written, uploaded and ended, a replaced gateway
  learns of it with nobody asking, and keepers give up what the store has.
  `SECANTUS_MODEL="<world or all>/<worlds visited>/<ends well: one in>[/<orders>]"
  cargo test -p secantus-cloud --lib model::worlds::chosen -- --ignored --nocapture`; for
  the larger ones with `CARGO_PROFILE_TEST_OPT_LEVEL=2`.
- `keepers/disk/faults.rs`: a keeper stopped before each write, sync, rename and
  removal, by a kill or a power cut, with what was not synced there, gone or half
  there; and again as it starts. `SECANTUS_FAULTS_STEPS`, `SECANTUS_FAULTS_DEEP`.
- `secantus-volume/tests/interleaved.rs`: `clean`, `delete`, a branch, an open and a
  late upload two at a time, all orders of their requests with up to two changes
  from one to the other (`SECANTUS_INTERLEAVED`).

**Measured** (2026-12-31, 4 shared cores with a load average of 1 to 7, clients,
gateway and three keepers on that one machine, rows of 200 bytes, 12 s each, over a
directory whose writes were made to take 30 ms, `SECANTUS_CLOUD_STORE_DELAY_MS`;
the last column adds 0.5 ms to every answer of a keeper,
`SECANTUS_CLOUD_KEEPER_DELAY_US`):

| commits a second (median, 99th percentile in ms) | without keepers | with | with, 0.5 ms away |
| --- | --- | --- | --- |
| MongoDB, 1 connection | 31 (32, 34) | 695 (1.4, 3.1) | 440 (2.1, 5.4) |
| MongoDB, 16 | 124 (124, 283) | 2047 (7.2, 20) | 1564 (9.5, 24) |
| PostgreSQL, 1 | 30 (32, 62) | 816 (1.1, 3.8) | 541 (1.8, 3.6) |
| PostgreSQL, 16 | 143 (63, 430) | 3843 (3.4, 13) | 2504 (4.7, 23) |

Requests that write, for 1,000 commits: 1,000 to 1,060 on one connection and 230 to 260
on 16 without keepers; 4 and 1 with them.

**A lost host, measured** (2026-12-31, the same machine, load average 4 to 5): the
gateway is killed with `kill -9`, another is started at once with an empty directory, and a
client reads the last acknowledged write, a database of 2,000 to 20,000 rows of 200
bytes, ten times each. With a directory as the store and nothing of the database's last
writes uploaded: 0.30 s for MongoDB (0.23 to 0.37), 0.80 s for PostgreSQL (0.70 to 0.88). With 30 ms
a write and 15 ms a read of the store and 0.5 ms a keeper's answer: 0.56 s (0.53 to 0.63) and
1.12 s (0.97 to 1.25). Noticing that the host is gone, and starting the other, are not
in it.

## Decisions for Joe

- CLAUDE.md says one session works on one Rust server. This plan touches both
  through the shared storage layer; the servers' own crates change only where
  they open a store.
- A cloud account with a spending limit: real object-storage latency and cost
  have to be measured on it.
