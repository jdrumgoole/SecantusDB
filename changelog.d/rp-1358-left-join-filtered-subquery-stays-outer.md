### A LEFT join to a filtered subquery or view keeps its WHERE below the join, as PostgreSQL does

`EXPLAIN` of a LEFT join whose nullable side is a filtered subquery or view
now prints PostgreSQL's plan. The pulled-up side is drawn as its table, with
the subquery's WHERE as that table's scan Filter, and the plan is priced.
Before, reading the side by name put the subquery's WHERE into the ON, so
a WHERE testing that column `IS NULL` produced a wrong Hash Anti Join. A
`select *` over the join was not pulled up at all.

#### Fixed

- `explain select e.a, s.y from e left join (select a as x, b as y from e
  where b = 'v1') s on s.x = e.a where s.y is null` printed `Hash Anti
  Join (rows=900)`. PostgreSQL 15 prints `Hash Left Join
  (cost=18.75..38.50 rows=1 width=7)` with `Filter: (e_1.b IS NULL)`.
  A pulled-up subquery's WHERE is a restriction of its relation, not one
  of the join's quals, so `reduce_outer_joins` leaves the join outer. The
  EXPLAIN pull-up now keeps an outer join's nullable side's WHERE below
  the join, on its relation, as it already did for a FULL join's side
  (`(SELECT * FROM k WHERE ...) k`). The join planner reads that form as
  the table `k` with those quals run in its scan, and they never count as
  ON quals. The same applies through a view.
- A star over such a join (`explain select * from e left join (select *
  from k where b = 'v1') s on s.a = e.a`) is now pulled up. It is written
  out as parse analysis expands it: each other FROM item's own star, and
  the side's columns by the names it shows. The plan prints `Hash Cond:
  (e.a = k.a)` over `Seq Scan on k` with its Filter, where it printed
  `Seq Scan on k s` and no Filter. A view as the side printed no Hash Cond
  at all.
- A LEFT join whose WHERE tests a nullable column `IS NULL` is now priced
  when that column's scan filter comes from the side's own WHERE, or from
  an ON conjunct that is not strict in it (`e2.b is null`, `e2.b is not
  distinct from 'v1'`). Only an ON conjunct that is strict in the column
  makes the join the anti join.
- The two-table join path no longer materialises a LEFT join's side
  written `(select * from k where ...) k` as a subquery. The general
  planner scans the table, as for a RIGHT or FULL join.
- Fixes RP-1358
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a filtered subquery tested is null on that column is priced]`,
  `test_plan[a left join to a filtered view tested is null on that column is priced]`,
  `test_plan[a left join to a filtered subquery read by name tested is null stays a left join]`,
  `test_plan[a left join to a filtered view read by name tested is null stays a left join]`,
  `test_plan[a star over a left join to a filtered view draws its hash cond]`,
  `test_plan[a left join on a restriction beside a filtered subquery's where is priced]`,
  `test_plan[a left join whose on tests the nullable column is null as its where does is priced]`,
  `test_plan[a left join whose on is not distinct from on the column its where tests is priced]`).
- Fixes RP-1854
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a join to a subquery keeping its column names draws its table]`).
- Files RP-1864 (a filtered subquery or view in a comma FROM list is not
  pulled up), RP-1865 (a LEFT join's ON repeating a restriction of its
  nullable side filters its scan twice) and RP-1866 (a nullable-side ON
  conjunct that is not a plain comparison stays a Join Filter).
