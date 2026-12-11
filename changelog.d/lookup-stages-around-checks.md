### A `$lookup` with stages around it counts mongod's interrupt checks

An `aggregate` whose `$lookup` on `localField` / `foreignField` mongod runs in
its slot-based engine, with a find layer in front of it (`$match`, `$skip`,
`$limit`) or classic stages behind it (`$project`, `$match`, `$addFields` and
the other stages that pass one document on for each), now prints mongod
8.2.11's `numInterruptChecks`, the first batch and each `getMore` alike. The
plan's `coscan` and `unwind` calls are counted over the rows the find layer
hands it, and with a classic stage behind it the cursor stage pulls the plan
in buffers of 32 documents, then twice as many, taking the global lock for
each and ticking the stages' checker as for any read.

#### Fixed

- Part of RM-1101: a `$lookup` with a find layer in front or a classic stage
  behind it printed no count
  (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_lookup_with_stages_around_it_counts_its_interrupt_checks`).
  Still open: a `$lookup` with an `$unwind` after it (mongod absorbs it into
  a classic `$lookup`), with a `pipeline`, behind a blocking `$sort`, and
  the other shapes the item lists.
