### A `$group` with stages after it counts mongod's interrupt checks

A classic `$group` or `$count` after `$addFields`-like stages, followed by
`$project`, `$addFields`, `$set`, `$unset`, `$replaceRoot`, `$replaceWith`
or a `$sort`, now prints mongod 8.2.11's `numInterruptChecks` on its
`aggregate` and `getMore` lines, where it printed none.

#### Fixed

- The stages after the `$group` tick the pipeline's interrupt checker once
  for each document they pass on, and a `$sort` after it pulls every group,
  on the first batch and on each `getMore` (300 groups then a `$project`:
  15 and a `getMore` of 5, as on mongod).

Trims RM-360 (tests/mongod_live/test_interrupt_checks.py::test_a_pipeline_line_counts_mongods_interrupt_checks)
