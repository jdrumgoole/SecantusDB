### A `$match` split around a `$project`, and a guarded comparison beside `$exists`, count their interrupt checks in a time-series `$unionWith`

The Rust MongoDB server printed no `numInterruptChecks` for a time-series
`$unionWith` whose `$match` stood behind an inclusion `$project` that keeps
some of the fields it names, or whose guarded comparison sat beside an
`$exists`. It now lays the sub-pipeline out as mongod's optimizer does
(`splitMatchByModifiedFields`: the conjuncts that depend on kept paths alone
move ahead of the `$project`) and counts the rest as a classic stage after the
cursor stage. A sub-pipeline of a union has lost `assumeNoMixedSchemaData`, so
an `$exists` has no bucket predicate and prunes no bucket; the read no longer
prunes by it there.

#### Fixed

- A time-series `$unionWith` with a `$match` behind an inclusion `$project`,
  or a guarded `$match` beside `$exists`, prints mongod 8.2.11's
  `numInterruptChecks`. Fixes part of RM-1101
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_union_match_the_optimizer_splits_around_a_project_counts_its_checks).
