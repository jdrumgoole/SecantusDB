### More time-series aggregates and `$lookup` caches count their interrupt checks

The Rust MongoDB server now prints `numInterruptChecks` for a time-series
aggregate with a `$sort`, a `$count` or counting `$group`, a block-processed
`$group`, an inclusion `$project` or a `$replaceRoot`, as mongod 8.2.11 counts
them: the unpacking stage and the cursor stage tick the pipeline's checker
(a `$sort` or `$group` pulls every measurement on its first `getNext`), a
group over the buckets' own `control.count` makes a call for each bucket and
none for each measurement, and a group the slot-based engine runs makes the
locks' checks only, with two more for each `getMore`. A collation and an index
of the collection's own no longer withhold the count, and a `pipeline`
`$lookup` whose cached prefix holds a `$skip`, a `$limit` or an `$unwind`
counts too.

#### Fixed

- Part of RM-1101: the shapes above print mongod's count; the rest stay open
  (tests/backlog/test_rm_1101_aggregate_checks.py::test_a_time_series_aggregate_with_a_blocking_stage_counts_its_interrupt_checks,
  ::test_a_pipeline_lookup_whose_cached_prefix_skips_limits_or_unwinds_counts_its_interrupt_checks).
