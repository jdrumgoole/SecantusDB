### A `$near` under a sort or a hint, and a transaction's first statement, count what mongod counts

The `Slow query` line of a `find` with a `$near` now prints mongod 8.2.11's
`numInterruptChecks` under a sort or a hint: the sort stage is built above
the one scan, a hint leaves the planner the hinted index alone, a hinted
compound index no predicate leads into is read whole with no scan built, and
a query the planner refuses (no geo index, a hint to an index that cannot
serve it, a hint naming none) makes the one check `prepare` makes after
`finishPrepare` fails as it does after it succeeds. A transaction's first
statement counts mongod's execution admissions over every earlier command of
its session, causal consistency on or off.

#### Fixed

- RM-1102 is closed: a `$near` under a sort or a hint
  (`tests/backlog/test_rm_1102_unmodelled_checks.py::test_a_near_under_a_sort_counts_its_checks`,
  `::test_a_near_under_a_hint_counts_its_checks`).
- A `hint` naming no index counts the planner's one interrupt check, as
  mongod's `prepare` does.
- Part of RM-355: a transaction's first statement took one execution
  admission too many for its own line's statistics read, and none for a
  `readConcern.afterClusterTime` it carries
  (`tests/backlog/test_rm_355_364.py::test_a_transactions_first_statement_counts_its_admissions`).
  The statement's interrupt checks, `commitTransaction`'s checks and its
  barrier `r`, and the restart row path stay open.
