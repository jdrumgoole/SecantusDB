### Rust PG server: a class-constant join beside an inequality is a priced Nested Loop

`EXPLAIN` of a two-table join whose every ON equality a WHERE constant
fixes, beside a comparison of both tables (`select e.b, k.b from e join k
on e.a = k.a where e.a = 3 and e.b < k.b`), now prints the plan PostgreSQL
15.20 does: a Nested Loop whose `Join Filter` is that comparison, over the
two scans each filtered by the constant, priced with the filter's
operators and selectivity.

#### Fixed

- Such a join printed an unpriced `Hash Join` on the equality the class
  had replaced, wherever the comparison was written (the ON, the WHERE, a
  comma join's WHERE). It is now the Nested Loop, with a Materialize over
  its inner side where that is cheaper, under an Aggregate or a GROUP BY
  too, and EXPLAIN ANALYZE counts its `Rows Removed by Join Filter`.
- Under VERBOSE the join is `Inner Unique` where the inner side's own
  constants fix a unique index: the filter is a join clause, so
  `innerrel_is_unique` checks the relation, as PostgreSQL does. Its lists
  are printed as for the join with no filter.
- Fixes RP-1573 (`tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join beside an inequality]`,
  `test_plan[a class constant join beside an inequality in its on]`).
  Files RP-2021: beside a further equality the filter still leaves a Hash
  Join on every equality.
