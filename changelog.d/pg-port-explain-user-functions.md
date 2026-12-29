### Rust PG server: EXPLAIN prices a user function's call, and jsonb columns

PostgreSQL charges a call of a user-defined function its declared
`COST` per row, and inlines a simple `LANGUAGE sql` function before it
plans. The Rust PostgreSQL server printed such a call in EXPLAIN as
`(...)`, or left it out, and priced nothing around it. It now prints,
inlines and prices the call as PostgreSQL 15.20 does, and runs it after
cheaper conditions.

A table with a `jsonb` column is now priced too. ANALYZE gathers the
column's statistics as PostgreSQL does, and its equality, ordering,
containment, key and path operators are estimated from them.

#### Fixed

- EXPLAIN prints and prices a user function's call, and a field of its
  composite result. Fixes RP-1970
  (`tests/backlog/test_rp_nonnullable.py::test_explain_prints_a_user_functions_call`,
  `tests/backlog/test_rp_nonnullable.py::test_explain_prices_a_user_functions_call`).
- A `LANGUAGE sql` function's call is inlined only where PostgreSQL's
  rules allow it: a strict function's body must be strict in every
  parameter.
- ANALYZE gathers a `jsonb` column's statistics, and EXPLAIN prices a
  scan of its table (`tests/backlog/test_rp_jsonb_estimates.py`).
- `j ?| ARRAY['a', 'k']` and `j ?& ARRAY['a']` over a `jsonb` column
  answered "operator does not exist: jsonb ?| text[]".
- An aggregate over a table with an array column, whose WHERE mixes a
  column comparison with an expression's, is priced.
- A FULL join that a WHERE reduces to a RIGHT join is drawn as a
  `Hash Right Join` over PostgreSQL's sides, and priced as PostgreSQL
  15.20 prices it; it was drawn as a LEFT join with its sides swapped.
  Fixes RP-1980
  (`tests/backlog/test_rp_nonnullable.py::test_a_full_join_reduced_to_right_is_drawn_right`,
  `tests/backlog/test_rp_nonnullable.py::test_a_full_join_a_where_reduces_is_priced`).
