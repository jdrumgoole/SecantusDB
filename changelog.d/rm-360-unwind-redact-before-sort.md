### An `$unwind` or `$redact` before a `$sort` after a classic `$group` counts mongod's interrupt checks

The `Slow query` line of an aggregate that groups classic after
`$addFields`-like stages, then runs an `$unwind` or a `$redact` and sorts
what it passes on, now prints mongod 8.2.11's `numInterruptChecks`, its
`getMore`s included. The `$sort` drains what those stages pass on, which is
fewer or more documents than there are groups.

#### Fixed

- `numInterruptChecks` for `[{$addFields}, {$group}, {$unwind}, {$sort}]`
  and `[{$addFields}, {$group}, {$redact}, {$sort}]`, with `$skip`s,
  `$limit`s and other such stages after them, where the line printed none.
  Part of RM-360
  (tests/mongod_live/test_interrupt_checks.py::test_a_pipeline_line_counts_mongods_interrupt_checks).
