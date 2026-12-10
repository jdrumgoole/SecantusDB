### The index build's `Slow query` line counts its interrupt checks as mongod's build thread does

A `createIndexes` over a non-empty collection writes two `Slow query` lines on
mongod, the connection's and the index build thread's. The build thread's now
carries `numInterruptChecks` as mongod 8.2.11 counts it: 49, plus one for each
document the scan reads, one for each key each index's bulk load inserts (an
array, a sparse or partial index, a wildcard or compound index insert as many
keys as mongod's), and four for each thousand documents read (the scan's
yield). The fixed 49 was split by build phase from `currentOp` at mongod's
index build failpoints and is charged at the matching points of the build.

#### Fixed

- The build thread's line counts its interrupt checks, as mongod's does,
  for one index or several, over an existing set of indexes, and for the
  shapes of key the indexes produce. Fixes RM-1104 in part
  (`tests/backlog/test_rm_355_364.py::test_an_index_build_counts_its_interrupt_checks`);
  the connection's own line is left open in RM-1104.
