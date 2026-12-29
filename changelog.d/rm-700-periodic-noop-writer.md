### A replica-set member writes mongod's periodic noops

`secantusd-mdb` now runs mongod's noop writer on a set member. Every
`periodicNoopIntervalSecs` (startup only, 1 to 10, default 10), it writes
`{op: "n", ns: "", o: {msg: "periodic noop"}}` to the oplog when nothing else
has written there since its last look. As on mongod, its first look only
notes where the oplog stands, and `writePeriodicNoops: false` (settable at
runtime) stops the writes. The oplog's newest time now keeps up with the
clock on an idle server, and a change stream's `executionStats` counts those
entries as mongod's does. The two parameters are answered, set and refused
as mongod 8.2.11 answers, sets and refuses them.

#### Added

- The periodic noop writer, `periodicNoopIntervalSecs` and
  `writePeriodicNoops`. Fixes RM-700
  (`tests/mongod_live/test_periodic_noop_writer.py`).
