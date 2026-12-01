### A `$sort` moves ahead of an `$unwind` behind any stage, as in `mongod`

`secantusd-mdb` moved a `$sort` ahead of an `$unwind` it reads nothing of
only when every stage before them was one its optimizer knew. `mongod`
8.2.11 does it anywhere in the pipeline, which shows in `explain` and in the
order of documents that compare equal.

#### Fixed

- The `$sort` moves behind a `$redact`, `$sample`, `$bucketAuto`,
  `$unionWith`, `$facet`, `$densify`, `$setWindowFields` or `$limit` too,
  and on past a `$lookup` or `$graphLookup` whose `as` it does not read; a
  `$limit` behind such a `$graphLookup` goes with the `$sort`. The `Slow
  query` line of such a pipeline prints its `numInterruptChecks`.
- A `$sort` no longer moves past the `$unwind` a `$lookup` absorbed
  (`[$lookup as z, {$unwind: "$z"}, {$sort: {n: 1}}]`).
- Fixes RM-912 (`tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_sort_goes_ahead_of_an_unwind_behind_a_redact`,
  `test_a_sort_goes_ahead_of_an_unwind_wherever_mongod_moves_it`).
