# Change streams

`secantusd-mdb` serves MongoDB change streams from a durable, single-node
oplog, as `mongod` 8.2 does. `pymongo`'s `Collection.watch()`,
`Database.watch()` and `MongoClient.watch()` all work: clients receive
`insert`, `update`, `replace` and `delete` events (and `drop`, `rename`,
`dropDatabase` and `invalidate`), get resume tokens, and can resume with
`resumeAfter`, `startAfter` or `startAtOperationTime`.

Change streams need the default replica-set persona. The server answers
`hello` as the primary of a one-member replica set named `secantus` unless it
is started with `--standalone`.

## Watch a collection

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as srv:
    client = MongoClient(srv.uri, directConnection=True)
    db = client["app"]
    db.create_collection("orders")

    cs = db["orders"].watch(max_await_time_ms=2000)
    db["orders"].insert_one({"_id": 1, "total": 9.99})
    event = next(cs)
    assert event["operationType"] == "insert"
    assert event["fullDocument"] == {"_id": 1, "total": 9.99}
    cs.close()
    client.close()
```

`db.watch(...)` watches every collection in the database and
`client.watch(...)` watches the whole server. A pipeline passed to `watch`
(`$match`, `$project` and so on) filters and reshapes the events as it does on
`mongod`.

A change stream cursor waits for events. Give it `max_await_time_ms`, as
above, or use `try_next()`, so a quiet stream returns control to your program.

## Resume tokens

Every event carries an opaque `_id` resume token. Pass it back to resume
the stream:

```python
event = next(cs)
token = event["_id"]
cs.close()

# Later, possibly in a new process — but only if the server's store survives
# (a `storage_path`, not a temporary one removed on stop).
cs2 = db["orders"].watch(resume_after=token)
```

A token is `mongod` 8.2's own: `{"_data": "<hex string>"}`, the KeyString
encoding of the event's cluster time, collection UUID, operation type and
document key. The server resumes from a token `mongod` made. Treat a token as
opaque, as with `mongod`.

`startAtOperationTime` is honoured too: pass the `Timestamp` from a
previous `hello` reply's `lastWrite.opTime.ts`, or any cluster time
returned in an `aggregate` reply's `operationTime`.

## Full document on update

By default, `update` events carry an `updateDescription` (faithful diff)
but no full document. Ask for the post-image:

```python
cs = db["orders"].watch(full_document="updateLookup")
db["orders"].update_one({"_id": 1}, {"$set": {"total": 19.99}})
event = next(cs)
assert event["fullDocument"] == {"_id": 1, "total": 19.99}
```

`updateLookup` reads the document as it is when the event is returned, which
can be later than the update. If the document has been deleted since,
`fullDocument` is `None`.

`whenAvailable` and `required` return the stored post-image, which needs
`changeStreamPreAndPostImages` enabled on the collection (next section).
Without a stored post-image, `whenAvailable` gives `None` and `required` fails
with error 47 (`NoMatchingDocument`): `Change stream was configured to require
a post-image for all update events, but the post-image was not found`.

## Pre-images via `fullDocumentBeforeChange`

Enable pre-image storage on the collection at creation time (or via
`collMod`):

```python
db.create_collection(
    "audit",
    changeStreamPreAndPostImages={"enabled": True},
)
db["audit"].insert_one({"_id": 1, "n": 1})

cs = db["audit"].watch(full_document_before_change="whenAvailable")
db["audit"].update_one({"_id": 1}, {"$set": {"n": 2}})
db["audit"].delete_one({"_id": 1})

update_ev = next(cs)
delete_ev = next(cs)
assert update_ev["fullDocumentBeforeChange"]["n"] == 1
assert delete_ev["fullDocumentBeforeChange"]["n"] == 2
```

When pre-images are not enabled on the collection, `whenAvailable` gives
`fullDocumentBeforeChange: None` and `required` fails with error 47
(`NoMatchingDocument`): `Change stream was configured to require a pre-image
for all update, delete and replace events, but the pre-image was not found`.

## Retention and durability

The oplog is a WiredTiger table in the store. With a store that is kept
(`secantusd-mdb --storage-path /path/to/store`, or
`MongoServer(storage_path=...)`), oplog entries survive a restart, and a
resume token made before the restart works after it.

The oplog is held to its **size in bytes** as mongod holds it
(`--oplog-size-mb`; 192 MB on macOS, else 5% of the free disk), and to nothing
else: there is no age limit. Past the size, the oldest whole entries go, plus
their paired pre-images, except those younger than `--oplogMinRetentionHours`
(mongod's flag; default 0, off); `replSetResizeOplog` changes the size and
that floor while the server runs. Tune with daemon flags (or the matching
`[oplog]` keys in `secantusd.toml`):

```bash
secantusd-mdb --oplog-size-mb 64 --oplogMinRetentionHours 24
```

The server prunes as it writes, and the `secantusAdmin.pruneOplog` command
(on `admin`) prunes immediately and replies `{pruned: <n>, ok: 1}`.

Resuming from a token whose oplog entry has been pruned fails with
`ChangeStreamHistoryLost` (code 286), which `pymongo` raises as
`OperationFailure`, so a client's usual handling of a failed resume applies.

## Querying the oplog directly

As on `mongod`, the oplog is a collection you can query:
`local.oplog.rs`. `find`, `count` and `aggregate` read the stored entries.
It is read-only to clients: a write to it is refused with error 73
(`InvalidNamespace`, `cannot write to local.oplog.rs`), as on `mongod`.

Use it to debug a change-stream pipeline or to see what was just written.
The entries have `mongod`'s oplog format: `ts`, `t`, `v`, `op` (`"i"`, `"u"`,
`"d"`, `"c"`, `"n"`), `ns`, `ui` (the collection's UUID), `o` (the
operation; for an update, a `$v: 2` diff), `o2` (the `_id` of the updated
document, for `op: "u"`) and `wall`.

```python
from pymongo import MongoClient

client = MongoClient("mongodb://127.0.0.1:27017/")
oplog = client["local"]["oplog.rs"]

# What just happened, newest first
for entry in oplog.find().sort("ts", -1).limit(10):
    print(entry["ts"], entry["op"], entry["ns"])

# All updates against a specific collection
for entry in oplog.find({"op": "u", "ns": "appdb.users"}):
    print(entry["o2"]["_id"], entry["o"]["diff"])

# Oplog window
oldest = oplog.find().sort("ts", 1).limit(1)[0]["ts"]
newest = oplog.find().sort("ts", -1).limit(1)[0]["ts"]
print(f"oplog covers {oldest} → {newest}")
```

`local` appears in `client.list_database_names()`, and `listCollections` on
it reports `oplog.rs` as a capped collection with its `size`.

Starting `secantusd-mdb` with the environment variable
`SECANTUS_DISABLE_OPLOG` set turns the oplog off. No oplog entries are then
written, so change streams and point-in-time recovery have nothing to read.
The oplog is on by default.

## Invalidation

A change stream ends with a final `invalidate` event when the watched
scope is destroyed:

- Collection-level watch: dropping or renaming the watched collection.
- Database-level watch: `dropDatabase` on the watched database.

A collection-level stream delivers the `drop` (or `rename`) event and then
`invalidate`; a database-level stream delivers `dropDatabase` and then
`invalidate`. The `invalidate` event is the last one: the cursor is then
closed (`cs.alive` is `False` in `pymongo`). To continue after an
invalidate, open a new stream with `startAfter` and the invalidate event's
token.

## Details

- Events written in a transaction carry `txnNumber` and `lsid`, and all events
  from one transaction share the commit's `clusterTime`.
- `$changeStreamSplitLargeEvent` is supported: the server adds `splitEvent`
  only to an event it split, as `mongod` 8.2.11 does.
- When nothing else has been written to the oplog for
  `periodicNoopIntervalSecs` (10 by default), the server writes a no-op
  there, as `mongod` does, so resume tokens keep up with the clock.
  `writePeriodicNoops: false` turns that off.
- The expanded events (`createIndexes`, `dropIndexes` and the other DDL
  events) are delivered only when the stream is opened with
  `show_expanded_events=True`, as on `mongod`. Without it the events are
  `insert`, `update`, `replace`, `delete`, `drop`, `rename`, `dropDatabase`
  and `invalidate`.

Open gaps are listed in
[`tasks/backlog-rust-mongodb.md`](https://github.com/jdrumgoole/SecantusDB/blob/main/tasks/backlog-rust-mongodb.md).
