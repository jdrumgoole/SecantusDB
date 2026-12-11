### A `$lookup` counts its interrupt checks as mongod's slot-based engine does

The slow-query line of an `aggregate` that is one `$lookup` on `localField` /
`foreignField`, and of each `getMore` of its cursor, prints `numInterruptChecks`
as `mongod` 8.2.11 does, for a hash join, a nested-loop join and an indexed
loop join over scalar, array, mixed, dotted and missing keys.

#### Added

- `numInterruptChecks` for a `$lookup` that is the whole pipeline. `mongod`
  runs it as one slot-based plan whose stages built with the query's yield
  policy check by time and count none; the checks are those of the plan's
  `coscan` and `unwind` stages, one in every 128 calls each stage has had,
  kept from batch to batch. The calls come from the plan `explain` prints
  (`gen_lookup.cpp`'s tree for each join strategy), run again for the rows
  each batch handed over.
- Narrows RM-1101: a `$lookup` with a `pipeline`, one with stages around it
  and the wider `$unionWith`, `$facet` and `$sample` shapes are still open
  (`tests/backlog/test_rm_1101_aggregate_checks.py::test_an_aggregate_line_counts_its_interrupt_checks`
  is now its regression test; the open part is
  `test_a_pipeline_lookup_counts_its_interrupt_checks`).
