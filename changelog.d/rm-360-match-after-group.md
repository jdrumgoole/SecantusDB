### A `$match` after a classic `$group`'s `$skip` or `$limit` counts mongod's interrupt checks

The `Slow query` line of an aggregate that groups classic after
`$addFields`-like stages, then a `$skip` or `$limit` and a `$match`, now
prints mongod 8.2.11's `numInterruptChecks`, its `getMore`s included: the
`$match` pulls until a group passes, so its ticks follow which groups do.

#### Fixed

- `numInterruptChecks` for `[{$addFields}, {$group}, {$skip}, {$match}]`
  and its `$limit` shapes, where the line printed none. Part of RM-360
  (tests/mongod_live/test_interrupt_checks.py::test_a_pipeline_line_counts_mongods_interrupt_checks).
