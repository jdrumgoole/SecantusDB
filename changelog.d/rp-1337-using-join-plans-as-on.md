### Rust PG server: a USING join is planned as the same join written with ON

PostgreSQL's parse analysis turns a USING join into an ON join
(`transformJoinUsingClause`). Outside a FULL join, each merged column
becomes the Var of the side it reads (`buildMergedJoinVar`), so the
planner sees nothing of the USING. This server kept a USING join's merged
column as a separate value of the joined row. Several parts of the
planner declined such a join: the join order search, a RIGHT join's
hashed side, a WHERE constant's equivalence class and the pull-up of a
subquery side. Each planned the join differently from its ON form.

Now a merged column outside a FULL join, its two sides of one type, is
the column of the side it reads (the right side's under a RIGHT join),
and nothing is computed for it. A WHERE that names it is planned as on
that column. EXPLAIN's pull-up reads a USING join as its ON form when
that lets it pull up a subquery side. A FULL join's `COALESCE`, and a
column whose sides differ in type, are computed as before.

#### Fixed

- `explain (costs off) select * from e right join k using (a)` is a
  `Hash Right Join` over `e` hashing `k`, as its ON form is. It was a
  `Hash Left Join` over `k` hashing `e`.
- `... from e join k using (b) where k.a > 3` scans the filtered `k`
  outer and hashes `e`, the order PostgreSQL picks.
- `... from e join k using (a) where a = 5` is a `Nested Loop` over
  `e` (`Filter: (a = 5)`) and `Index Scan using k_pkey on k` (`Index
  Cond: (a = 5)`). The constant reaches both sides, where before it was
  a `Hash Join`.
- `select e.b from e join (select a, b from k where b = 'v1') s using (a)`
  pulls the subquery up: `Hash Cond: (e.a = k.a)` over `k` filtered,
  where before it printed `Seq Scan on k s` with no filter and no Hash
  Cond.
- A comma item beside a JOIN USING (`from e join k using (a), f where
  f.b = e.b`) is searched with the other tables, as PostgreSQL does
  (RP-1671, in part).

Fixes RP-1337 (tests/backlog/test_rp_explain_costs.py::test_plan[a right using join hashes its preserved side as its on form does], tests/backlog/test_rp_explain_costs.py::test_plan[a using join with a where on one side is joined in its on form's order], tests/backlog/test_rp_explain_costs.py::test_plan[a using join's merged column constant reaches both sides], tests/backlog/test_rp_explain_costs.py::test_plan[a using join's filtered subquery side is pulled up])
Fixes RP-1671 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a comma item beside a join using is searched])
