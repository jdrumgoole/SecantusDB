### Rust PG server: EXPLAIN prices a join on a cast key beside a column pair

`EXPLAIN` of a two-table join whose ON casts a key to another integer type
beside a column pair (`e.a::bigint = e2.a and e.b = e2.b`) printed a Hash
Join with every cost zero. The hash join model took only a first clause of
two types (`int84eq`); a further clause had to be of one type on both sides.
Every clause now takes the same rule, one type or two of the same
`integer_ops` or `float_ops` family, so the join prints PostgreSQL 15's
costs, with the cast written first or second, on either table, or over an
expression (`(e.a + 1)::bigint`).

#### Fixed

- Fixes RP-1388 (tests/backlog/test_rp_explain_costs.py::test_plan[a join on a cast key beside a column pair is a hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on a cast of an expression beside a column pair is a hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on a column pair beside a cast key is a hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on a cast of the right key beside a column pair is a hash join])
- Filed RP-1924: the anti join of the same shape (`... where e2.a is
  null`), with a cast or an expression key beside the column pair, is still
  drawn as a LEFT join with every cost zero.
