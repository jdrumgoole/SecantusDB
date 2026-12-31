### The error that came first, and `$queryStats` write concerns as mongod keeps them

#### Fixed

- On the MongoDB server, an `updateMany` that failed on one document while
  its filter would have failed on a later one answered the later error. It
  answers its own, as `mongod` does
  (`tests/mongod_live/test_failing_update_yields.py`).
- `$queryStats` records a command's `writeConcern` as `mongod` parsed it, with
  `wtimeout` and `provenance`, and none when it names no `w`
  (`tests/mongod_live/test_query_stats.py`).
- `serverStatus.batchedDeletes` counts are ints while they fit one.
