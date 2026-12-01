### The Rust MongoDB server reads only the part of the oplog a query needs

Every read of `local.oplog.rs` copied and decoded the whole oplog, so finding
its newest entry took longer the more there was to read. A read now seeks to
where its `ts` comparisons start, stops where they end or its limit is
reached, and reads backwards for `$natural: -1`, as mongod's does. With about
5,000 entries and a debug build, the reads measured went from 175-209 ms to
0.7-1.6 ms. `explain` of one, which said there was no such collection, now
reports mongod's plan, and its counts come from running the read.

A cursor over a capped collection now fails, as mongod's does, when the
document it stopped at has since been deleted to make room. It used to go on
from the oldest document left, returning a result with documents missing and
no error.

#### Fixed

- `local.oplog.rs`: `find`, `count`, `distinct`, `aggregate` and tailable
  finds are bounded by `ts`, and cursors over it stream. Their log lines count
  what was read, and the yield in which a forward scan waits for writes in
  flight. A hint that names no index is refused, and a filter that can match
  nothing is planned as mongod plans it there. Fixes RM-1048
  (tests/backlog/test_rm_found_oplog_scan.py::test_an_oplog_read_examines_only_what_it_needs).
- Capped collections: a `find` or `aggregate` cursor whose position was
  deleted answers `CappedPositionLost` (136) at its next `getMore`. Fixes
  RM-1065
  (tests/backlog/test_rm_found_oplog_scan.py::test_a_cursor_that_lost_its_place_in_a_capped_collection_dies).
- Execution statistics: the entry past a scan's far bound, which ends the
  scan, counts as one work rather than two, for clustered scans too.
