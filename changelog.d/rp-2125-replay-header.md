### A row the MongoDB server wrote before a crash no longer comes back with its old tuple header

#### Fixed

- A SQL row's `xmin` and `ctid` are kept beside its record (RP-1074). A row
  `secantusd-mdb` writes loses them, so SQL reads it with neither. If
  `secantusd-mdb` was killed after an acknowledged update, the next open
  rolled the store back to its stable timestamp, which restored the header.
  It then replayed the update onto the row with that header merged in, and
  SQL read the row as the version it no longer was: `(1, 11, '(0,1)', '724')`
  rather than `(1, 11, NULL, NULL)`. The data itself was right.
- The PostgreSQL server logs each statement as one transaction, and every
  row version it writes takes a header in it. So the replay now looks at a
  whole oplog entry. An update whose entry has no op on that row's header
  came from the MongoDB server: it is applied to the record as stored, and
  the stale header goes, as it does when the write is first made. A
  record's own `__sys_*` fields, which a MongoDB client may hold, are kept
  as before. Crash recovery and point-in-time restore both apply the rule.
- The change is in `secantus-storage`, which `secantusd-mdb` links too.
  Fixes RP-2125
  (tests/backlog/test_rp_storage_model.py::test_a_row_mongodb_wrote_before_a_crash_comes_back_without_its_header,
  crates/secantus-storage/tests/tuple_headers.rs::a_row_the_mongodb_server_updated_before_a_kill_has_no_header).
