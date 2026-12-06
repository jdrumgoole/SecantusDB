### Rust MongoDB server: an aggregate's `$group` read by a DISTINCT_SCAN tries its plans and uses the plan cache

A sorted or filtered `$group` that mongod answers with a DISTINCT_SCAN now
plans the same way mongod does. When more than one index can serve it, the
aggregate tries those DISTINCT_SCANs against each other, and
`serverStatus.metrics.query.multiPlanner` counts the trial. The winner is
written to the plan cache, keyed and created from the query, the sort, the
fields the `$group` reads and its key, exactly as `$planCacheStats` lists it
on mongod 8.2.11. A later run takes the active entry in place of a trial.
Before this, only `explain` ran the trial: the aggregate itself tried
nothing and cached nothing.

#### Fixed

- Fixes RM-989 (tests/backlog/test_rm_found_2026_12_01_group_distinct_trial.py::test_a_group_answered_by_a_distinct_scan_tries_and_caches_its_plan)

#### Known gaps

- RM-1088: the entry has no `estimatedSizeBytes`, which mongod lists
  (tests/backlog/test_rm_found_2026_12_01_group_distinct_trial.py::test_a_distinct_scan_groups_cache_entry_sizes_as_mongod).
