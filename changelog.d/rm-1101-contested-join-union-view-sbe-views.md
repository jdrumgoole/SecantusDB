### A `$lookup` sub-pipeline's contested plan, a `$unionWith` of a view and a `$lookup` beside a view count their interrupt checks

`numInterruptChecks` on the aggregate and its `getMore`s now follows
mongod 8.2.11 for more `$lookup` and `$unionWith` shapes. A `$lookup`
sub-pipeline's query goes through the collection's plan cache as any query
does, so a plan two indexes contest is tried twice and then served from the
cache (one check for its scan) where this server printed none. A
`$unionWith` over a view runs the view's pipeline ahead of its own, with a
pipeline of its own, or with stages after it (which mongod moves ahead of
the union, with a copy at the end of its pipeline) now counts. A `$match`
the optimizer moves ahead of a nested `$lookup` is moved here too, and a
plain `$lookup` beside one over a view or a time-series collection runs in
the classic engine, as one secondary namespace that is a view keeps every
`$lookup` of the pipeline out of the slot-based engine; a view's `$lookup`
shares the plan cache entry of its collection's.

#### Fixed

- RM-1101 (partly): the shapes above. Regression tests:
  `tests/backlog/test_rm_1101_aggregate_checks.py`
  (`test_a_lookup_or_union_through_the_plan_cache_counts_its_interrupt_checks`,
  `test_a_plain_lookup_ahead_of_a_time_series_lookup_counts_its_interrupt_checks`).
  Still open there, as gap tests: a contested join through `let` and
  `$expr`, a `$match` on an unwound `$lookup` field the `$lookup` absorbs,
  and a collection-less `$unionWith`.
