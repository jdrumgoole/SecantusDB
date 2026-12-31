### Majority reads show only what a crash cannot take

A `readConcern: "majority"` read on `secantusd-mdb` returned the latest data, a
`w: 1` write included that was not in the journal yet. A client could read a
document, the server could be killed, and the document was gone after the
restart. The same held for snapshot reads and for change streams.

The server now keeps a majority-commit point, as `mongod` does on a set of one
member: the newest write that is in the journal with every write before it. The
journal flusher moves it every 100 ms, and so does a write with `j: true` or
`w: "majority"` before it is acknowledged. Majority reads read at that point and
wait for nothing, so they cost what they did. Reads with the default read
concern, `local`, are as they were.

#### Fixed

- `find`, `aggregate`, `distinct`, `count` and `getMore` with `readConcern:
  "majority"`, or with it as the cluster-wide default, read at the
  majority-commit point; a cursor's each batch at the point as it is then.
- `readConcern: "snapshot"` without `atClusterTime` reads at the point.
  `afterClusterTime` with `majority` or `snapshot`, and `atClusterTime`, wait for
  the point to reach that time, and fail with `mongod`'s error when `maxTimeMS`
  is over first.
- `readConcern: "linearizable"` writes a no-op oplog entry and answers once it is
  in the journal, as `mongod` does: about 100 ms, and twice that for a `getMore`.
  It answered at once before. A standalone refuses it (123).
- Change streams deliver an event once it is committed, and `updateLookup` looks
  the document up as it is committed.
- `hello`, `replSetGetStatus` and a majority read's `operationTime` report the
  committed optimes, and not the newest write's, as committed.
- Tests: `crates/secantusdb/tests/majority_reads.rs` and
  `crates/secantus-cloud-worker/tests/majority_reads.rs` (a server killed while
  clients write and read), `crates/secantus-storage/tests/majority_point.rs`, and
  `tests/mongod_live/test_majority_commit_point.py`.
