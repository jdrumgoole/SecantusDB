### A contested `distinct` uses the plan cache

The Rust MongoDB server now looks a `distinct` whose query several indexes
could answer up in the plan cache, as mongod 8.2 does: the trial's winner is
cached with `createdFromQuery.distinct`, and from the next run the active
entry's plan runs in place of a trial.

#### Fixed

- A contested `distinct` ranked its candidate plans past the plan cache and
  left no entry in `$planCacheStats`.
  Fixes RM-967 (tests/backlog/test_rm_040_split.py::test_a_contested_distinct_is_cached)
