### `$planCacheStats` sizes an entry with a `$not` over several predicates

The Rust MongoDB server now reports `estimatedSizeBytes` for a plan cache
entry whose query negates a conjunction, such as `{b: {$not: {$gt: 1,
$lt: 90}}}`. It builds mongod's `PlanCacheIndexTree` for the canonical
`{$nor: [{$and: [...]}]}`: a `NOR` over an `AND` of one untagged node per
predicate, which gives mongod 8.2.11's 3618 bytes on macOS arm64.

#### Fixed

- `$planCacheStats` no longer leaves `estimatedSizeBytes` out for a `$not`
  over several predicates.

Fixes RM-694 in part (tests/backlog/test_rm_found_2026_11_08_rm341.py::test_a_not_of_several_predicates_reports_its_size)
