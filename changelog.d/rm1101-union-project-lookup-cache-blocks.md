### Interrupt-check counts for a union's `$match` and `$project`, and a `$lookup` whose cache stands beside a blocking stage

`numInterruptChecks` now prints `mongod` 8.2.11's count for two more aggregate shapes that printed none, and no longer prints a wrong one for a third.

#### Fixed

- A `$unionWith` of a time-series collection whose pipeline holds a `$match` and a `$project` is counted as classic stages. The union's sub-pipeline is built again from the view's definition without `assumeNoMixedSchemaData`, so a comparison on a measurement keeps the mixed-schema guard in the buckets' predicate and the query is not the slot-based engine's. Printed 8 and 9 for `[$project, $match]` over 700 measurements where `mongod` counts 10 and 9; a `$match` with no such guard (`$ne`, `$exists`, a bound on the time field) beside a `$project` prints none.
- A `$lookup` whose sub-pipeline has a `$sort` ahead of the first stage a `let` variable reaches, or a `$sort`, `$group` or `$count` behind it, is counted: the sequential document cache stands behind the stages no variable reaches, the first document runs them and keeps their output, and the stages behind it run over the kept documents for each local document. A `$limit` behind that stage that the source does not fill is counted too; one that has its count before the source runs dry (the cache never freezes) still prints none.

Partly fixes RM-1101 (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_union_sub_pipeline_with_a_match_and_a_project_is_run_classic`, `::test_a_pipeline_lookup_whose_stages_block_around_its_cache_counts_its_interrupt_checks`).

The RM-688 gap test `test_a_queued_db_check_counts_one_interrupt_check` read the queued row once, which can come before the run's thread reaches the wait that counts its check (read as 0 on a loaded CI runner); it now waits for the count to appear.
