### A `$limit` behind an `$unwind` that keeps every document reaches the `$sort` ahead of it

The Rust MongoDB server now copies a `$limit` right behind an `$unwind`
with `preserveNullAndEmptyArrays: true` ahead of that `$unwind`, as
mongod 8.2's optimizer does, and merges `$limit`s side by side. A `$sort`
in front takes the copy in and sorts as a top-k: `[$group, $sort,
$unwind, {$limit: 50}]` over 300 groups sorts 20,650 bytes, as mongod
does, where it sorted all 123,900. `explain` lists the copies and the
`$sort`'s `limit`, through stacked `$unwind`s and in a `$facet` too.

#### Fixed

- Fixes RM-903 (tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_sort_takes_a_limit_through_an_unwind_that_keeps_all,
  tests/backlog/test_rm_found_2026_12_02_rm903.py::test_a_limit_is_copied_ahead_of_an_unwind_that_keeps_all).

#### Filed

- RM-1079: no copy is listed when a smaller `$limit` already stands ahead.
- RM-1080: a `$sort` in a `$facet` after a `$group` counts too few bytes.
