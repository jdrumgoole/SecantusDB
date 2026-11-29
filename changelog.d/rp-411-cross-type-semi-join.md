### Rust PG server: an IN or EXISTS across two integer types is planned and priced as a join

PostgreSQL compares an `int4` with an `int8` through a cross-type operator
(`int48eq`, `int84eq` and their kin). Those operators are hashable members
of the one `integer_ops` family, so a clause between the two types hashes
and is priced as a same-type one is, and its EXPLAIN shows no coercion. The
server's EXPLAIN declined such an IN, EXISTS or NOT EXISTS subquery and
printed an unpriced Seq Scan. It also left a join of two integer columns of
different types unpriced. Both are now planned and priced as PostgreSQL 15
plans them. A semi or anti join's selectivity is now bounded by the inner
join's, as `eqjoinsel` bounds it. The rows returned do not change.

#### Fixed

- `explain select * from e where a::bigint in (select a from k)`, over a
  unique `k.a`, prints PostgreSQL 15's `Hash Join (cost=27.50..45.26
  rows=1000 width=7)` on `((e.a)::bigint = k.a)`.
- An IN over a bigint column (`e.a in (select a from g)`) is a priced
  `Hash Semi Join`. The EXISTS form over a unique column is a priced
  `Hash Join`, and the NOT EXISTS form a priced `Hash Anti Join`.
- `explain select e.* from e join g on e.a = g.a`, joining an `int4`
  column to an `int8` column, is priced (`Hash Join (cost=27.50..57.25
  rows=1000 width=7)`, hashing `e`), where every cost printed zero.
- `explain select * from e where a + 0 in (select a from e e2 where e2.b =
  'v3')` estimates `rows=100`, not 500. `eqjoinsel` bounds a semi join's
  selectivity by the inner join's (`Ssemi <= N2 * Sinner`), which bites
  where `eqjoinsel_semi` falls back to its default of one half.

Fixes RP-411, in part (tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery across types is planned as a join], tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery over a column of another integer type is a hash semi join], tests/backlog/test_rp_explain_costs.py::test_plan[an exists over a unique column of another integer type is an inner join], tests/backlog/test_rp_explain_costs.py::test_plan[a not exists over a column of another integer type is a hash anti join])
Fixes RP-1307 (tests/backlog/test_rp_explain_costs.py::test_plan[a join of an int4 column to an int8 column is a priced hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a join of an int4 column to a unique int8 column is a priced hash join])
Fixes RP-1308 (tests/backlog/test_rp_explain_costs.py::test_plan[a semi join of an expression key is bounded by its inner join])
