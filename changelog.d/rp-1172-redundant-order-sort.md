### EXPLAIN prints no Sort for a join's ORDER BY column that a WHERE constant fixes

`secantusd-pg` printed an unpriced Sort when a two-table join's ORDER BY
column was fixed by a WHERE equality to a constant, as in `select e.b, k.b
from e join k on e.a = k.a where e.b = 'v1' order by e.b`. PostgreSQL 15
puts the constant in the column's equivalence class, which makes the sort
key redundant (`pathkey_is_redundant`), so it sorts nothing. EXPLAIN now
prints the join's cheapest path, priced as for the same query without the
ORDER BY. The ORDER BY column still counts in the join's width when the
select list does not take it, as PostgreSQL's resjunk entry does.

#### Fixed

- A fixed ORDER BY column prints no Sort over the narrow join path and over
  joined rows. This covers a column, an output alias, an ordinal, a comma
  join, either direction, `NULLS FIRST`, and a LEFT join's preserved side.
  It also covers a column fixed through an inner join's clause (`where k.a =
  5 order by e.a` is PostgreSQL's Nested Loop into `k_pkey`, width 10).
- The constant must belong to the column type's operator family. `e.a =
  5::bigint` fixes an integer column. `e.a = 5.0` compares `(e.a)::numeric`,
  so the column is not in the constant's class, and that query keeps its
  Sort, as in PostgreSQL.
- `EXPLAIN ANALYZE` of such a join also prints no Sort. The counts below it
  are the ones the same select prints without the ORDER BY. A side the WHERE
  filters is not counted yet (RP-1349).
- Fixes RP-1172 (`tests/backlog/test_rp_explain_costs.py::test_plan[an order by a column a where fixes sorts nothing]`,
  `test_plan[an order by an alias a where fixes sorts nothing]`,
  `test_plan[an order by a join key a where fixes sorts nothing]` and seven
  more; `constant_in_class_tests::family_not_cast` in
  `crates/secantus-pg/src/scan_estimate.rs`).
- Files RP-1348: one table's ORDER BY that a WHERE fixes still prints a Sort,
  and a fixed key beside another stays in the Sort Key. Files RP-1349: EXPLAIN
  ANALYZE counts no rows below a two-table join whose WHERE filters one side.
