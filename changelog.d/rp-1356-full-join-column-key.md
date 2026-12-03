### Rust PG server: a FULL join on a column key is priced, and a join side bounded on an indexed key reads its Index Only Scan

`EXPLAIN` of a FULL join on an equality of two columns prints PostgreSQL
15.20's plan and costs, a hash or a merge full join as PostgreSQL picks it,
and a join whose side is bounded on an indexed key (`(select a as x from k
where a < 10) s`) hashes that side's Index Only Scan, as PostgreSQL does.

#### Fixed

- `explain select * from e full join e e2 on e.a = e2.a` printed every cost
  zero; it is `Hash Full Join (cost=27.50..56.25 rows=1000 width=14)`, as
  in PostgreSQL. Over tables never analysed it is the `Merge Full Join`
  PostgreSQL picks.
- A FULL join's paths are costed with the join clause's `eqjoinsel` over
  both keys' MCV lists: on a skewed key the merge rescans the repeated
  value and loses to the hash, as in PostgreSQL, where the plain formula
  chose a merge.
- A join side whose WHERE bounds a key an index holds, where the scan
  reads only that index, was declined, so the join printed zeros over a
  `Seq Scan`; it is the `Index Only Scan` PostgreSQL hashes, in a FULL,
  LEFT or inner join, and under an aggregate.
- Fixes RP-1356 (`tests/backlog/test_rp_explain_costs.py::test_plan[a full join on a column key over analysed tables is priced]`,
  `test_plan[a full join to a subquery bounded on its key]`,
  `test_plan[a full join on a skewed key is priced by its mcv list]`,
  `test_plan[a left join to a subquery bounded on its key]`).
- Fixes RP-1569 in part (`test_plan[an aggregate over a join of an index range is priced]`);
  an aggregate of an expression over a join stays open.
- Files RP-1854 (a join to a subquery that keeps its column names draws
  the subquery's alias and loses its scan's qual), RP-1855 (EXPLAIN
  ANALYZE of a join to a pulled-up subquery draws a Subquery Scan with no
  counts) and RP-1856 (an inner join of two subqueries bounding an indexed
  key is an unpriced hash join where PostgreSQL merges).
