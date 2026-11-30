### A `$match`, `$redact` or `$unwind` before a classic `$group`, `$count` or `$sort` counts mongod's interrupt checks

The `Slow query` line of an aggregate such as `[{$unwind}, {$group}]` now
prints mongod 8.2.11's `numInterruptChecks`, its `getMore`s included: a stage
before the one that drains it is pulled once for each document it passes on,
not each it takes. `$match`es side by side behind another stage are now one,
as on mongod.

#### Fixed

- `numInterruptChecks` for a `$match`, `$redact` or `$unwind` before a
  classic `$group`, `$count` or closing `$sort`, where the line printed none.
  Part of RM-360
  (tests/mongod_live/test_interrupt_checks.py::test_a_pipeline_line_counts_mongods_interrupt_checks).
- `explain` listed `$match`es side by side behind another stage apart, where
  mongod joins them into one `$and`, and a streamed pipeline of them counted
  too many interrupt checks (15 to mongod's 13). Fixes RM-932
  (tests/backlog/test_rm_found_2026_11_30_rm360.py::test_matches_side_by_side_are_one).
