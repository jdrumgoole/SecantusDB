### Rust MongoDB server: a `dbCheck` batch counts mongod's interrupt checks under every write concern

A `dbCheck` run's `numInterruptChecks` in `currentOp` now moves batch by
batch as mongod 8.2.11's does, and its `batchWriteConcern` is parsed as
mongod parses a write concern.

#### Fixed

- A batch's wait for its write concern follows mongod's sync mode: the
  wait for no oplog holes under `j` or `fsync`, the journal flush under
  `j` with no other node to wait for, and the wait for replication under a
  majority. Every write concern used to wait as a majority's did, and a
  majority with `j: false` waited for the journal too.
- The run's throttle sleep counts the two checks of mongod's `sleepFor`,
  and its reads no longer check or yield for the clock: mongod's run reads
  with no plan executor.
- A `batchWriteConcern` with an unknown field, a `w` out of range, a
  non-boolean `j`, or both `j` and `fsync` is refused with mongod's
  error; any object used to be taken.

Fixes RM-688, in part (tests/backlog/test_rm_688_db_check.py::test_a_db_check_makes_mongods_interrupt_checks, tests/backlog/test_rm_688_db_check.py::test_a_batch_write_concern_is_parsed_as_mongods).
