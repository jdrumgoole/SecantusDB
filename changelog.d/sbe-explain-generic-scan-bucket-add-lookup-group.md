### SBE explain: multi-field index bounds, a `$bucket` over an `$add`, groups over two joins

`explain` now prints, and `executionStats` runs, more of the slot-based plans
`mongod` 8.2.11 builds, each compared against a live `mongod`.

#### Added

- An `ixscan_generic` over the bounds of two or more fields, covering or
  fetching: `IndexBoundsChecker::checkKey` and the generic scan's seek and
  skip counting are ported (RM-543, `tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_find_shapes_are_explained_as_sbe`).
- A `$group` or `$bucket` whose key is an `$add` of fields and numbers,
  compiled as `ExpressionAdd`'s fast path with `makeBalancedTree` operand
  trees; a `$group` over an index scan that reads top-level fields (RM-071,
  `tests/backlog/test_rm_057_084.py::test_explain_of_a_bucket_over_an_expression_in_sbe`).
- A `$group` on the `as` field of two joins, and on a dotted `as` (RM-827,
  `tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_among_other_pushed_stages_is_explained_as_sbe`).

#### Fixed

- A `$group` that `$push`es `$$ROOT` followed by a `$sort` counted 28,102
  sorted bytes against `mongod`'s 14,329: a record read from storage is now
  sized as classic values over its bytes (RM-071,
  `tests/backlog/test_rm_057_084.py::test_explain_of_a_pushed_root_group_and_sort_counts_the_sort`).
