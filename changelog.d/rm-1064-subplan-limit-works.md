### `explain` no longer works a filled LIMIT under a SUBPLAN once too often

A SUBPLAN now answers end-of-stream without working its input once that input
is at its end, as mongod 8.2's `SubplanStage::doWork` does, so the LIMIT below
it reports the works mongod reports.

#### Fixed

- `explain` of a `find` with a limit and a rooted `$or` counted one work too
  many on the LIMIT below the SUBPLAN.
  Fixes RM-1064 (tests/backlog/test_rm_found_oplog_scan.py::test_a_limit_under_a_subplan_is_not_worked_at_its_end)
