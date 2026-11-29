### A `$skip` and a `$limit` side by side after a classic `$group` count mongod's interrupt checks

The `Slow query` line of an aggregate whose classic `$group` or `$count` is
followed by two `$skip`s, two `$limit`s, or a `$skip` and a `$limit` beside
each other now prints mongod 8.2.11's `numInterruptChecks`, where it printed
none.

#### Fixed

- The stages are modelled as mongod's optimizer leaves them: two `$skip`s
  run as one of their sum, two `$limit`s as the smaller, and a `$skip` and a
  `$limit` stay as written, in either order (checked against mongod's
  `explain`). Part of RM-360
  (tests/mongod_live/test_interrupt_checks.py::test_a_pipeline_line_counts_mongods_interrupt_checks).
