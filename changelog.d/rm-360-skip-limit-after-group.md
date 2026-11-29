### A `$skip` or `$limit` after a classic `$group` counts mongod's interrupt checks

An `aggregate` that groups (or `$count`s) what stages like `$addFields`
pass on, and then skips or limits the groups, now prints mongod 8.2.11's
`numInterruptChecks` on its `Slow query` line and on its `getMore`s', where
it printed none: a `$skip` pulls the groups it drops, and a `$limit` answers
the end without asking once it has passed its count.

#### Fixed

- RM-360, in part: a `$skip` or `$limit` after a classic `$group` or
  `$count`, measured against mongod 8.2.11 in
  `tests/mongod_live/test_interrupt_checks.py` (`aggregate grouping after
  an $addFields, then a $limit` and twelve more scenarios).
