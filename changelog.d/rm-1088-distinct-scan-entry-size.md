### Rust MongoDB server: a DISTINCT_SCAN plan cache entry reports its `estimatedSizeBytes`

A `$group` answered by a DISTINCT_SCAN caches its plan, and `$planCacheStats`
now lists that entry's `estimatedSizeBytes` as mongod 8.2 does: a whole-index
`PlanCacheIndexTree` naming the winner's index, and each candidate's
`DistinctScanStats` sized like an index scan's.

#### Fixed

- Fixes RM-1088 (tests/backlog/test_rm_found_2026_12_01_group_distinct_trial.py::test_a_distinct_scan_groups_cache_entry_sizes_as_mongod)
