### A nested loop's index qual beside a filter of another column is priced

`EXPLAIN` of a nested loop whose indexed side has an index qual and a
condition no index serves -- `select e.b from e join k on e.a < k.a where
k.a = 5 and k.b <> 'x'` -- now prints PostgreSQL's costs and plan instead
of zeros over two Seq Scans: the `=` is the `Index Cond` and the `<>` the
`Filter`. The other condition may also be an equality, a range, an `IN`
list, a pattern or an `OR` over columns no index holds. It may be a `<>`
of the indexed column too. A `LEFT JOIN`'s nullable side is priced the same
way, and so is a parameterized scan under a Memoize.

Two plans that were already priced also changed. A bitmap heap scan under
a join now prints its `Recheck Cond` and `Index Cond` instead of one
`Filter`. A Memoize's costs are now summed as PostgreSQL's arm64 build
sums them, where the last digit printed could be a cent low.

#### Fixed

- `nest_loop_estimate` accepted an indexed side a join inequality reads
  only where its quals were all `<>`, all bounds or equalities of one
  column, or on no indexed column. It now accepts a mix
  (`quals_index_one_column`). The parameterized scan takes the selectivity
  of its own index quals alone (`MeasuredWhere::index_selectivity`), not
  the whole filter's.
- Fixes RP-1244 (tests/backlog/test_rp_explain_costs.py::test_plan[a nested loop over an index equality beside another column's not-equal is priced])
- Fixes RP-1446 (tests/backlog/test_rp_explain_costs.py::test_plan[a nested loop's bitmap scan prints its recheck and index conditions])
- Fixes RP-1447 (tests/backlog/test_rp_explain_costs.py::test_plan[a memoized scan's rescan is summed as postgres sums it])
- Filed RP-1443: a filter the Index Cond implies (`a = 5 and a <> 7`) is
  still printed.
- Filed RP-1444: a nested loop whose join bound reads a later index
  column, the leading one held by a constant, is still unpriced.
- Filed RP-1445: one over an index equality beside an `OR` that reads the
  indexed column is still unpriced.
