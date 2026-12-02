### An IN subquery over float arithmetic is planned and priced as PostgreSQL's hash join

On the Rust PostgreSQL server, `EXPLAIN` of `select * from e where a in
(select a + 1 from f)`, with `f.a` a float8, now prints PostgreSQL 15.20's
`Hash Join (cost=41.00..65.56 rows=500 width=7)` over the subquery's
`HashAggregate`. Before, it printed the plain scan. A scan filtered by float
arithmetic compared with a constant is priced too.

#### Fixed

- Arithmetic with a `real`, `double precision` or `numeric` operand is an
  expression the planner reads, each operand coerced to the input of the
  operator PostgreSQL resolves. An integer constant becomes the input
  type's constant (`f.a + '1'::double precision`). A `real` column stays
  bare under the cross-type `float48pl` (`r.a + '1'::double precision`).
  Such an expression is the key of an IN subquery's semi join. It is also
  a priced filter where it is compared with an integer constant
  (`where a + 1 > 5` over a float8, `cost=0.00..21.00 rows=333`), where
  every cost printed zero before.
- Fixes RP-411 in part
  (`tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery over float8 arithmetic is a hash join over its aggregate]`,
  `test_plan[an in subquery over real arithmetic is a hash join over its aggregate]`).
  Fixes RP-423 in part
  (`tests/backlog/test_rp_explain_costs.py::test_plan[estimate of a numeric comparison of an expression]`).
  Fixes RP-1784 (`tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by float8 arithmetic]`,
  `test_plan[a scan filtered by a range of float8 arithmetic]`,
  `test_plan[a scan filtered by real arithmetic on the right]`).
  Files RP-1785: an analysed table with a `numeric` column prints every
  cost as zero.
