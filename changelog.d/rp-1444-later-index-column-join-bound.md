### Rust PG server: EXPLAIN prices a join bound on a later index column beside a leading equality

`EXPLAIN` of a nested loop whose join clause bounds a later column of an
index while a constant holds its leading column (`select e.b from e join
c2 on e.a < c2.y where c2.x = 5`, an index on `c2 (x, y)`) printed zero
costs. It now prints PostgreSQL 15's plan and costs. The scan parameterized
by the outer row takes both quals as its Index Cond, `((x = 5) AND (y >
e.a))`, and both bound it (`btcostestimate`'s `indexBoundQuals`), so each
scan reads a third of the leading equality's rows rather than the whole
index. Where that scan wins (two bounds, `e.a < c2.y and e.a > c2.y`), its
Index Cond is printed in index column order, the leading equality first,
as PostgreSQL prints it.

#### Fixed

- Fixes RP-1444 (tests/backlog/test_rp_explain_costs.py::test_plan[a nested loop bounding a later index column is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a nested loop bounding a later index column below a leading equality])
- Filed RP-1999: the join planner ignores `enable_hashjoin`,
  `enable_mergejoin`, `enable_nestloop` and `enable_material`.
