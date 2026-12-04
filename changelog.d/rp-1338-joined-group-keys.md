### A grouping over a join prints its keys as PostgreSQL does, and chained FULL USING joins keep their merged column

EXPLAIN of a GROUP BY over a join printed an expression key's columns as the
server's internal joined-row keys, and a FULL USING join's merged column as
one. Building the fix turned up a wrong answer: a USING join over another
USING join on the same column returned NULL for the merged column of a row
that only the outer join's right side holds.

#### Fixed

- A `secantusd-pg` EXPLAIN of a grouping over a join prints each key as
  PostgreSQL 15.20 does. `group by a` over `e full join k using (a)` is
  `Group Key: COALESCE(e.a, k.a)`, not `""."0".a`. `coalesce(e.a, k.a)`,
  `upper(e.b)` and `e.a + k.a` print their columns qualified instead of as
  quoted internal keys. An expression over a merged column prints that
  column as its `COALESCE` (`(COALESCE(e.a, k.a) + 1)`, previously
  `?column?`), and under two FULL USING joins the `COALESCE`s nest.
- `x1 full join x2 using (a) full join x3 using (a)` returned `a` NULL for
  a row only `x3` holds, and grouped it under NULL. Each join named its
  merged columns by their position in its own USING list, so the outer
  join's `a` took the inner join's key and the row kept only one of the two
  values. A merged column is now named by the two columns it merges.
- Fixes RP-1338 (`tests/backlog/test_rp_explain_costs.py::test_plan[a full using join's merged group key prints its coalesce]`,
  `test_plan[a coalesce group key over a full join prints its columns]`,
  `test_plan[an expression group key over a join prints its columns qualified]`,
  `test_plan[an expression group key over a full using join's merged column]`,
  `test_plan[a merged group key over two full using joins nests its coalesce]`).
- Fixes RP-1995 (`tests/backlog/test_rp_found_rp1338.py::test_a_full_using_join_over_another_keeps_its_merged_column`).
  Files RP-1996: a GROUP BY over a join that is ordered by its keys is
  hashed and then sorted, where PostgreSQL sorts the join below a
  GroupAggregate.
