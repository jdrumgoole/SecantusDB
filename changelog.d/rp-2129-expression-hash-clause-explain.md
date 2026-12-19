### EXPLAIN draws a join on an expression over a joined side as the Hash Join it runs as

A join whose ON is one equality of expressions over its two sides, one of
them itself a join (`... join zs on zs.a = (e.a + g2.a) % 1000`), is drawn
by EXPLAIN as a `Hash Join` (or `Hash Left Join`) with that clause as its
`Hash Cond` and the other side under a `Hash`, as PostgreSQL 15.20 plans
it (`hash_inner_and_outer` takes any clause whose sides read disjoint
relations). It was drawn as a `Nested Loop` with the clause as its
`Join Filter`, though the server already ran it as a hash join on each
row's computed key.

#### Fixed

- Partly fixes RP-2129
  (`tests/backlog/test_rp_expression_join_keys.py::test_an_expression_over_two_relations_is_a_hash_clause`,
  `tests/backlog/test_rp_expression_join_keys.py::test_a_left_join_on_an_expression_over_two_relations_is_hashed`).
  Still open: the join order search does not weigh a clause on an
  expression of one relation, and such a chain is not priced.
