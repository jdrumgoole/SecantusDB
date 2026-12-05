### EXPLAIN VERBOSE prints a `Result`'s Output, and prefixes the columns beside an InitPlan

`secantusd-pg`'s `EXPLAIN VERBOSE` now prints the target list of a
FROM-less SELECT's `Result` as its `Output`, the InitPlans' included, and
qualifies the scan's columns when an InitPlan is present, as PostgreSQL
15.20 does.

#### Fixed

- `explain (verbose) select a, (select 1) from e` printed `Output: a, $0`
  and no Output under the InitPlan's `Result`; it prints `Output: e.a, $0`
  and `Output: 1`, since the InitPlan's range table entry makes every Var
  prefixed (`useprefix`). A qual's InitPlan (`where b = (select
  'v3'::text)`) prefixes the scan's Output and Filter the same way.
- `explain (verbose) select 1` printed `Result` alone; it prints `Output: 1`.
  An operator over constants prints as the Const PostgreSQL folds it to
  (`select 1 + 1` is `Output: 2`, `'a' || 1` is `'a1'::text`), and a
  `||` over a date's output, which is stable, is kept as written.
- Fixes RP-1744 (`tests/backlog/test_rp_target_initplans.py::test_verbose_over_an_initplan`,
  `test_verbose_result_output`). Files RP-2062 (a UNION ALL's FROM-less
  arms print no Output), RP-2063 (no `Limit` over a FROM-less `select 1
  limit 1`) and RP-2064 (a FROM function's `Function Scan` under VERBOSE).
