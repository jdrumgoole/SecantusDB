### EXPLAIN pulls a view, a CTE or a subquery that is a JOIN's side up into the join

The Rust PostgreSQL server's EXPLAIN planned a view, a CTE or a FROM
subquery on one side of a JOIN as a `Subquery Scan`. It then printed the
join with no `Hash Cond`, or put the outer ON on the subquery's own join.
PostgreSQL first pulls such a side up into the query (`pull_up_subqueries`),
and the join reads the side's table directly. `explain select e.b, kv.b from
e left join kv on kv.a = e.a` (with `kv` the view `select * from k`) now
prints `Hash Cond: (e.a = k.a)` over `Seq Scan on k`. A LEFT JOIN to `(select
k.a from k join u on u.a = k.a) s` now prints PostgreSQL 15's `Hash Right
Join` on `(k.a = e.a)` over the pair's own `Hash Join` on `(k.a = u.a)`. The
rows were right before and are unchanged.

#### Fixed

- `secantus-pgplan` (`subquery_pullup.rs`, `pull_up_join_sides`): before an
  EXPLAIN (not ANALYZE) plans or removes a join, each JOIN side that is a
  view other than a security barrier one, a CTE read once that `inline_cte`
  inlines, or a non-LATERAL FROM subquery is replaced by its own FROM item:
  one relation, or a join of them with ON clauses. The side's body must be
  a plain SELECT whose outputs are bare column references. Every reference
  to its columns is rewritten to the column it reads. Its WHERE is moved
  first into the ON of an inner join, or of an outer join it is the nullable
  side of. On a side no join above null-extends, it goes first into the
  WHERE. A view over a view pulls up a step at a time. A relation pulled up
  under a name the FROM already reads is named `e_1`, `e_2`, ... as EXPLAIN
  names it. A query this cannot rewrite whole is planned as written: one
  with an unqualified reference to a column the side shows, a star, a
  sublink, a USING join or a LATERAL item. So is a side with a WHERE under a
  FULL join (filed as RP-1328).
- `secantus-pg` (`explain.rs`): a `Group Key` over a join's column printed
  the joined-row key (`k<U+001F>b`). It now prints `k.b`, as the Sort above
  an aggregate already did.

Fixes RP-1157 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a view a query reads hashes on its on], tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a subquery of a join keeps each on in its join])
Fixes RP-1151 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a group by over a join prints its key], tests/backlog/test_rp_explain_costs.py::test_plan[a group key over a join is qualified])

Filed while working it: RP-1325 (an inner join nested in another keeps
its written order), RP-1326 (a security barrier view's trivial Subquery
Scan), RP-1327 (an outer join's ON constant on its nullable side is not an
index condition), RP-1328 (a FULL join to a filtered subquery prints no
Filter).
