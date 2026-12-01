### A second `$group` or `$count` after a classic `$group` counts mongod's interrupt checks

The `Slow query` line of an aggregate that groups classic after
`$addFields`-like stages, then groups or counts those groups again, now
prints mongod 8.2.11's `numInterruptChecks`, its `getMore`s included. The
second `$group` drains the stages before it and passes on its own groups; a
`$count` passes its one document on through the `$project` mongod expands it
into.

#### Fixed

- `numInterruptChecks` for `[{$addFields}, {$group}, {$group}]` and
  `[{$addFields}, {$group}, {$count}]`, with `$sort`s, `$unwind`s, `$redact`s
  and `$addFields`-like stages between them, and `$skip`s and `$limit`s after
  them, where the line printed none. Part of RM-360
  (tests/mongod_live/test_interrupt_checks.py::test_a_pipeline_line_counts_mongods_interrupt_checks).
