### Rust MongoDB server: a `$match` moves ahead of a `$sort` or `$unwind` behind any stage

A `$match` behind a `$sort`, `$unwind` or `$project` it does not depend on
now moves ahead of them wherever they stand, as mongod 8.2.11's optimizer
moves it, rather than only within the run of stages at the pipeline's front.

#### Fixed

- `[{$sample}, {$unwind: "$a"}, {$sort: {n: 1}}, {$match: {x: {$gt: 1}}}]`
  now lists `$sample`, `$match`, `$sort`, `$unwind`, as mongod does; the
  `$match` filtered last before.

Fixes RM-1073 (tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_match_goes_ahead_of_a_sort_and_an_unwind_behind_any_stage)
