### A `$match` or `$redact` left after an aggregate's read counts mongod's interrupt checks

An `aggregate` whose stages after its cursor stage include a `$match` or a
`$redact` (one on a field an `$addFields` computes, say) now prints
mongod 8.2.11's `numInterruptChecks` on its `Slow query` line and on its
`getMore`s', where it printed none: the filter pulls from its source until a
document passes, and the calls of those it drops count with the next one.

#### Fixed

- RM-360, in part: a `$match` or `$redact` after the read, measured against
  mongod 8.2.11 in `tests/mongod_live/test_interrupt_checks.py`
  (`aggregate matching after an $addFields` and five more scenarios).
