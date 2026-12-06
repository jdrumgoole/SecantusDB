### Rust PG server: a LIMIT over a FULL join of a table and a pair returns PostgreSQL's rows

`select x.c, y.c, z.c from t4 y full join (u1 x join t5 z on x.a = z.b) on
y.b = x.b limit 7` (tables never analysed, `u1.a` the primary key) returned
seven rows other than PostgreSQL 15.20's, in both written forms. Under a LIMIT
PostgreSQL weighs startup costs. It picks a Hash Full Join hashing `y` whose
outer side is the pair as a Nested Loop of `z` and a Materialize of `x`,
which costs nothing to start. This server ran the pair as a Hash Join, so the
first rows were different ones.

The LIMIT search (`join_order::plan_searched`) declined any FULL join when a
base table had a parameterized scan. Here that scan was `u1_pkey` probed by
`z`'s rows, so the join ran as written. That scan's parameterization is
resolved inside the pair, below the FULL join, and PostgreSQL joins each FULL
side whole before the FULL join (`join_is_legal`). The FULL join's inputs are
then unparameterized, which is what the search models. The search now
declines only a scan whose outer table lies across a FULL join's sides.

#### Fixed

- `secantus-pg`: `build_base_lists` declines a parameterized scan only when it
  crosses a FULL join's sides, not whenever the query holds a FULL join.

Fixes RP-1761 (tests/backlog/test_rp_chain_order_large.py::test_a_limit_over_a_full_join_to_a_pair_returns_postgres_rows).

Filed RP-2100: EXPLAIN of that LIMIT still draws the written plan, unpriced
(tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a full join of a table and a pair]).
