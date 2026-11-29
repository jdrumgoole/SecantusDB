### A `$sort` and `$limit` after a classic `$group` count mongod's interrupt checks

An `aggregate` whose classic `$group` is followed by a `$sort` with a
`$limit` (a `$skip` between them included) now prints the
`numInterruptChecks` mongod 8.2.11 does on its line and its `getMore`s'.

#### Fixed

- The `$limit` folds into the `$sort`, which still pulls every group;
  the stages after the `$group` are counted by the groups it passes on.
  Part of RM-360 (tests/mongod_live/test_interrupt_checks.py::test_a_pipeline_line_counts_mongods_interrupt_checks).
