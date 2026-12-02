### A read names the plan its trial chose, and a write's `let` bounds its index scan

An `aggregate`, `count` or `distinct` over a rooted `$or` whose branches
several indexes could serve now names the index each branch read, with or
without an `$expr`. An update, a delete or a `findAndModify` now uses its
`let` variables to choose an index, as mongod 8.2.11 does.

#### Fixed

- `planSummary`, in the profile entry and the `Slow query` line, names the
  plan that ran for a contested `aggregate`, `count` or `distinct`.
- A `distinct` over a rooted `$or` tries each branch's indexes, rather than
  preferring one that holds the key it returns.
  Fixes RM-939 (tests/backlog/test_rm_found_2026_11_30_rm363.py::test_a_contested_or_with_an_expr_names_each_branch_it_tried, tests/backlog/test_rm_found_2026_12_01_rm939.py::test_a_contested_or_names_the_plan_that_ran)
- A write filtered by `{$expr: {$eq: ["$b", "$$x"]}}`, with `x` in its
  `let`, reads the index on `b`; it scanned the whole collection.
  Fixes RM-970 (tests/backlog/test_rm_found_2026_12_01_rm939.py::test_a_let_variable_bounds_a_writes_index_scan)
