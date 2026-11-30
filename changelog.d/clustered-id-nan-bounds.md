### A clustered collection's `_id` ranges are bounded as mongod bounds them

An `$expr` range on a clustered collection's `_id` lost every document whose
`_id` was of another type than the operand. It now returns them, and a
comparison of `_id` to NaN or to an infinity is a bounded scan.

#### Fixed

- `{$expr: {$gt: ["$_id", 2]}}` (and `$gte`, `$lt`, `$lte`) on a clustered
  collection bounded its scan by the operand's type, so the string, document
  and boolean `_id`s that match were left out. The scan is now open at its
  other end, as on mongod 8.2.11.
  Fixes RM-947 (`tests/backlog/test_rm_clustered_explain.py::test_an_expr_range_on_a_clustered_id_holds_across_types`).
- `explain` of `{_id: {$gt: NaN}}` or `{_id: {$lt: NaN}}` on a clustered
  collection was a plain `COLLSCAN`; it is a `CLUSTERED_IXSCAN` (`NaN` to
  `Infinity`, and `NaN` to `NaN`), as are the empty ranges `$gt: Infinity`
  and `$lt: -Infinity`.
  Fixes RM-822 (`tests/backlog/test_rm_clustered_explain.py::test_an_id_against_nan_is_a_bounded_clustered_scan`,
  `test_an_id_range_at_an_end_of_the_numbers_keeps_its_bounds`).
- `{_id: {$gte: NaN}}` was bounded `NaN` to `NaN`, not `NaN` to `Infinity`.
  Fixes RM-853 (`tests/backlog/test_rm_clustered_explain.py::test_an_id_gte_nan_is_bounded_to_infinity`).

Files RM-948 (reads still recheck a comparison the bounds decide, so the
numbers above NaN are planned but not returned) and RM-949 (MinKey and
MaxKey operands).
