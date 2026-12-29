# Backup & point-in-time recovery

SecantusDB supports two recovery models:

1. **Snapshot backup / restore** — a consistent copy of the whole database at the
   moment the backup was taken.
2. **Point-in-time recovery (PITR)** — rebuild the database as it was at *any*
   target time, by replaying the oplog forward.

Both are **offline restores**: they produce a fresh data directory that you then
point a *new* server at (`secantusd-mdb --storage-path <dir>`). Hot in-place restore over a live
WiredTiger connection isn't supported — real `mongod` restores work the same way
(stop, swap the data directory, start).

```{note}
This page is about `secantusd-mdb`. For the PostgreSQL server, use `pg_dump`:
see [Backup and restore](postgres-server.md#backup-and-restore).
```

## The interface

The MongoDB server, `secantusd-mdb` ([see the servers](servers.md)),
provides:

- the `restore` subcommand, `secantusd-mdb restore`;
- the `secantusAdmin.*` wire commands, which work while the server is
  running;
- the `--oplog-archive-dir` server flag.

| Command | Arguments | Does |
| --- | --- | --- |
| `secantusAdmin.backupArchive` | `outputPath` (required) | Writes a consistent `.tar.gz` of the store to that path on the server. |
| `secantusAdmin.restoreArchive` | `archivePath`, `targetDir` (required); `allowExisting` (default `false`) | Extracts an archive into `targetDir`, a fresh directory to start a server on. |
| `secantusAdmin.archiveBaseSnapshot` | `archiveDir` (required) | Writes a base snapshot, `base-<head>.tar.gz`, into the archive directory. |
| `secantusAdmin.pruneOplog` | | Truncates the oplog to its size and retention now. |
| `secantusAdmin.pruneTtl` | | Expires TTL-indexed documents now. |

All paths are on the server's file system. With `--auth` on, each command
needs the privilege listed in
[Authentication](authentication.md#authorization-rbac).

The server stores data in WiredTiger and writes a **mongod-shaped oplog**, so
a backup carries everything a restore needs.

## How it works

PITR is **snapshot + oplog replay**. The pieces:

### The oplog

Every write a server accepts is recorded in a mongod-shaped operations log
(surfaced as `local.oplog.rs`), stored in the same WiredTiger connection as the
data. Each entry mirrors mongod's shape — `ts` (a `Timestamp(secs, ord)`), `op`,
`ns`, `ui` (collection UUID), `o`, `o2`, `wall` — and uses the same op codes:

| `op` | Meaning | `o` payload |
|------|---------|-------------|
| `i` | insert  | the inserted document |
| `u` | update  | `{$v: 2, diff}` for an operator update (a dotted-path `updateDescription`), or the whole replacement document |
| `d` | delete  | the deleted `_id` (in `o2`) |
| `c` | command (DDL) | `create` (with collection options as siblings), `createIndexes`, `dropIndexes`, `collMod`, `drop`, `dropDatabase`, `renameCollection` |
| `n` | no-op   | heartbeats / replica-set init — skipped on replay |

Because the oplog lives beside the data, a WiredTiger checkpoint captures both
consistently, and a backup archive is **self-contained**: it carries the oplog up
to the checkpoint.

### The applier

Recovery opens a stopped source (a backup archive or a stopped server's data
directory — a *live* directory can't be opened, WiredTiger holds a single-writer
lock), then replays the oplog forward into a fresh target, **stopping before the
first entry past the target time**. Each entry is applied through the server's
**ordinary write paths** — `i` inserts, `d` deletes by `_id`, `c` re-runs the DDL
— so the documents, indexes, collection options, and natural (insertion) order
come out exactly as they were produced live.

- An **operator update** (`{$v: 2, diff}`) is rolled forward by re-applying the
  `updateDescription` to the document's current state (`updatedFields` are set,
  `removedFields` unset, `truncatedArrays` shortened) — the inverse of how the
  oplog diff was computed. A **replacement update** simply restores the whole `o`.
- During replay the target's own oplog emission is **suppressed**, because the
  oplog is the *input*, not something to regenerate. (See
  [resume continuity](#change-stream-resume-continuity) for the opt-in exception.)
- Collection options (`capped` / `size` / `max` / `validator` / `viewOn` / …) and
  index / `collMod` (incl. TTL `expireAfterSeconds` retunes) / rename DDL are all
  reconstructed.

### The manifest

Every backup archive embeds a small `pitr-manifest.json` describing the oplog
range it can recover to — floor / head seq, the floor / head timestamps and
wall-clock times, and whether the oplog still reaches genesis (an un-pruned
front). It's advisory (restore reads the oplog directly) but lets tooling report a
backup's recoverable range without opening WiredTiger.

## Snapshot backup

`secantusAdmin.backupArchive` forces a WiredTiger checkpoint and tars the consistent
file set into a single `.tar.gz`. Over the wire it's the
`secantusAdmin.backupArchive` command — taken **against the live server** (a
consistent snapshot off WiredTiger's `backup:` cursor, no downtime):

```python
from pymongo import MongoClient

admin = MongoClient("mongodb://127.0.0.1:27017")["admin"]
admin.command({"secantusAdmin.backupArchive": 1, "outputPath": "/backups/db.tar.gz"})
```

Restore the snapshot by extracting it into a fresh directory — with the
`secantusAdmin.restoreArchive` command — then start a new server on it. A plain snapshot restore lands you at the
backup's checkpoint; for an arbitrary target time, use PITR below.

## Point-in-time recovery

Recovery replays the oplog into a fresh store, stopping at a target timestamp or
wall-clock time. With neither, the whole oplog is replayed ("latest").

### CLI

```bash
# restore reads a store directory, not a .tar.gz. To recover from a backup
# archive, extract it first:
mkdir /restore/extracted && tar xzf /backups/db.tar.gz -C /restore/extracted

# Recover to a cluster timestamp (seconds[,ordinal]); here 2026-06-17T14:30:00Z:
secantusd-mdb restore --source /restore/extracted \
                     --target-dir /restore/at-1430 \
                     --to-timestamp 1781706600

# Or to a precise cluster timestamp (seconds[,ordinal]):
secantusd-mdb restore --source /path/to/stopped-data-dir \
                     --target-dir /restore/exact \
                     --to-timestamp 1781716542,7

# Without --to-timestamp, the whole oplog is replayed
# ("latest"). Then start a server on the result:
secantusd-mdb --storage-path /restore/at-1430
```

`--source` is a stopped server's data directory, an extracted backup
archive, **or** a PITR
archive directory (see [Arbitrary window](pitr-arbitrary-window)
below — auto-detected). `--target-dir` must be a fresh path.

```{note}
`restore` refuses a backup archive itself (the `.tar.gz`) with `source has
no oplog to replay: <path> holds no store` (exit 2): extract it first.
Releases up to 0.5.3-beta.199 also refused an extracted backup that no
server had opened; on those, start a server on the extracted directory once
and stop it.
```

```{note}
The `restore` subcommand is `secantusd-mdb restore`. Its options are
`--source`, `--target-dir`, `--to-timestamp` and `--preserve-oplog`; it takes a
cluster timestamp, not a wall-clock time.
```

### Over the wire

The Rust server has no `secantusAdmin.restoreToTimestamp` command: a restore
is the `secantusd-mdb restore` subcommand run against a stopped source.

### Transactions

Every statement in a multi-document transaction shares one commit timestamp, so
the timestamp cut is always **all-or-nothing** for a transaction — a recovery
point never lands in the middle of one.

## The recovery window

### Live oplog (the simple case)

The simplest restore replays onto an **empty** base, which is exact whenever the
source oplog still reaches genesis — i.e. it still begins with the `initiating set` entry, so nothing was truncated from the front.
The recovery window is then what the **oplog** holds, which mongod bounds by
its size and nothing else: there is no age limit. Size it for the horizon you
need, and, as mongod does, ask for a floor of hours with
`--oplogMinRetentionHours`, under which no entry is truncated whatever the
size:

```bash
secantusd-mdb --oplog-size-mb 20480 --oplogMinRetentionHours 168   # keep a week, however big the oplog gets
```

(or `[oplog] size_mb` and `min_retention_hours` in `secantusd.toml`). The rule of thumb: *keep enough
oplog and you can rewind to any point in it.* If the oplog has been pruned past
genesis and no archive is configured, this restore **fails loudly** rather than
silently rebuilding a partial database.

(pitr-arbitrary-window)=
### Arbitrary window: oplog archiving + base snapshots

To recover to a time *before* the live oplog floor — without keeping the entire
oplog live — turn on **oplog archiving** and take periodic **base snapshots** into
the same directory:

```bash
secantusd-mdb --storage-path /data --oplog-archive-dir /pitr-archive
```

With `--oplog-archive-dir` set, the rows `prune_oplog` is about to drop are first
written to durable segment files (`oplog-<start>-<end>.seg`) in that directory.
Take base snapshots on demand with the wire command below:

```python
admin.command({"secantusAdmin.archiveBaseSnapshot": 1, "archiveDir": "/pitr-archive"})
```

Each writes a `base-<headSeq>.tar.gz` into the directory. To recover, point
`restore` at the **archive directory** (the CLI auto-detects it):

```bash
secantusd-mdb restore --source /pitr-archive --target-dir /restore/at-T \
                     --to-timestamp 1781082000      # 2026-06-10T09:00:00Z
```

Restore picks the newest base snapshot at or before the target time, extracts it,
and stitches the archived oplog forward onto it up to the target — so any moment
in the archived history is reachable. If the base snapshots plus segments don't
cover the requested time (a gap), it fails loudly rather than returning a
truncated database.

Segments chain as mongod's oplog fetcher chains its batches: each begins with
the entry the one before it ended at (the server keeps the newest archived
entry in its oplog for the purpose), so the entries alone prove that nothing
lies between two segments. If the oplog was truncated while no archive was
taking its entries (the server ran without `--oplog-archive-dir`), the next
segment does not begin where the last ended, and a restore that needs entries
past that point is refused, naming the position after which the archive has a
gap. Take a base snapshot after the gap to restore from there.

## Crash recovery

WiredTiger journals every commit and syncs the journal every 100 ms, as
`mongod`'s journal flusher does; which writes wait for that sync, and what
`--sync-on-commit` changes, is in
[Configuration](configuration.md#durability--sync_on_commit). After a crash
the server recovers as `mongod` does: WiredTiger replays its journal, the
oplog is truncated after `local.replset.oplogTruncateAfterPoint`, and the
oplog after the last stable checkpoint is replayed into the data.

## A data directory `mongod` wrote

`secantusd-mdb` opens a data directory `mongod` 8.2 wrote as a one-member
replica set, stopped cleanly or killed: a killed one is recovered as
`mongod`'s own restart recovers it. It serves the set under the set's own
name, and `mongod` can open the directory again afterwards (and opens one
SecantusDB wrote). Never both at once: WiredTiger's lock makes the second
server exit. What it cannot serve yet is refused by name before anything is
written: a set of more than one member, a time-series collection, an index
build `mongod` left unfinished, a text index or a `2dsphere` index of
version 1 or 2, users and roles, and a feature compatibility
version other than 8.2. (`2d`, `hashed`, wildcard and version 3 text and
`2dsphere` indexes are served.)

## Change-stream resume continuity

By default the restored data directory starts a **fresh oplog timeline** — the
replayed history isn't carried into the target, so a change stream on the restored
server resumes only from the restore point forward (this matches `mongorestore`).

Pass `--preserve-oplog` (`secantusd-mdb restore`) to carry the replayed oplog onto the restored
directory **verbatim** — same seq, timestamp, and pre-images. A change stream on
the restored server can then resume from a [resume token](change-streams.md)
minted *before* the restore point, because the rows that token references are
present.

## Quick reference

| Task | CLI | Wire command |
|------|-----|--------------|
| Snapshot backup | — | `secantusAdmin.backupArchive` |
| Extract a snapshot | — | `secantusAdmin.restoreArchive` |
| Restore to a time | `secantusd-mdb restore --to-timestamp` | — |
| Restore "latest" | `secantusd-mdb restore` (no bound) | — |
| Carry oplog for resume | `--preserve-oplog` | — |
| Take a base snapshot | — | `secantusAdmin.archiveBaseSnapshot` |
| Restore from an archive dir | `secantusd-mdb restore --source <dir>` | — |
| Enable oplog archiving | `--oplog-archive-dir DIR` | — |
| Truncate the oplog now | — | `secantusAdmin.pruneOplog` |
| Expire TTL documents now | — | `secantusAdmin.pruneTtl` |

## Notes & limitations

- Restore is **offline**: it writes a fresh data directory you then start a new
  server on. There is no in-place / hot restore (neither does `mongod`).
- The source must be a **stopped** server's data directory (or an extracted backup archive) —
  WiredTiger's single-writer lock forbids opening a live one. Take a
  `backupArchive` from the live server instead, then restore from that.
- Base snapshots are taken on demand: the operator runs `archiveBaseSnapshot`
  explicitly.
- See [Change streams](change-streams.md) for the oplog model, [Running in
  production](production.md) for a deployment shape, and
  [Compatibility](compatibility.md) for the broader divergence list.
