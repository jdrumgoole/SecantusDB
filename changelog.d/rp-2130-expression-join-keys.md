### A streamed join on an expression key computes each row's key once

A join on one expression equality (`e.a % 200 = g2.a % 200`), streamed to an
aggregate or a select, compared every pair of rows through its ON. That is
quadratic in the sides: 2,000 by 2,000 rows took 220 s in a debug build.
Now the held side's key is computed once for each row and each streamed
batch's as it comes, as PostgreSQL's Sort or Hash computes it, and the rows
are hashed on it: the same join takes 1.1 s, for inner, left and full joins
alike. The materialised join already did this.

A LEFT or FULL join keys each row it emits even over an empty side, as
PostgreSQL's Hash Left Join does. So `n1 left join n0 on 10 / n1.a = n0.a`,
with a 0 in `n1` and `n0` empty, is now 22012 there too; before, it counted
5 rows.

A probe of 20 expression-key joins answers as PostgreSQL 15.20 does, plans
included: inner, left, right and full joins; NULL and empty sides; key
errors; casts; and an extra ON filter.

Fixes RP-2130:

- `tests/backlog/test_rp_expression_join_keys.py::test_a_merge_join_on_expression_keys_merges`
- `::test_an_outer_join_keys_its_rows_over_an_empty_side`

#### Found

- **RP-2129:** a join on an expression over two relations
  (`zs.a = (e.a + g2.a) % 1000`) is a Nested Loop's Join Filter. PostgreSQL
  hashes on it. In a debug build the query took 212 s. The three-table
  search declines any join with an expression key.
  Gap test: `tests/backlog/test_rp_expression_join_keys.py::test_an_expression_over_two_relations_is_a_hash_clause`.
