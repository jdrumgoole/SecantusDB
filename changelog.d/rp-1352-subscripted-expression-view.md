### Rust PostgreSQL server: a view over a subscripted expression can be created

`create view s as select (array[1, 2])[1] as x` failed with 42601 `syntax
error at or near "["`, though the SELECT itself ran. The server stores a
view as the text its parse tree deparses to, and the deparser (libpg_query's)
wrote `ARRAY[1, 2][1]`, which does not parse. It kept the parentheses only
for a list of node types, and the list was incomplete: `ARRAY(SELECT ...)`,
`CASE`, `COALESCE`, `GREATEST`, `LEAST` and a `COLLATE` lost theirs too,
before a subscript and before a field (`(coalesce(c, c)).a`). It now follows
PostgreSQL's grammar, which takes a subscript or a field without parentheses
only after a parameter or a `(SELECT ...)`, and a subscript after a column.

`pg_get_viewdef` also prints three more kinds of subscript as PostgreSQL
15.20 does.

#### Fixed

- `secantus-pg-query`: `deparseAIndirection` parenthesises every argument
  `c_expr` in `gram.y` needs parenthesised.
  Fixes RP-1352 (tests/backlog/test_rp_found_rp1226.py::test_view_over_a_subscripted_array_expression,
  tests/backlog/test_rp_found_rp1352.py::test_view_over_a_subscripted_expression).
- `pg_get_viewdef` names an unaliased subscripted column as the view does
  (`arr[1] AS arr`), not `"?column?"`.
  Fixes RP-1602 (tests/backlog/test_rp_found_rp1352.py::test_pg_get_viewdef_names_a_subscripted_column).
- `pg_get_viewdef` prints a jsonb subscript (`t.j['a'::text]`) instead of
  falling back to the view's text as written.
  Fixes RP-1603 (tests/backlog/test_rp_found_rp1352.py::test_pg_get_viewdef_of_a_jsonb_subscript).
- `pg_get_viewdef` and EXPLAIN leave out a subscript's implicit cast
  (`arr[s]` over a smallint, not `arr[(s)::integer]`).
  Fixes RP-1604 (tests/backlog/test_rp_found_rp1352.py::test_a_subscripts_implicit_cast_is_not_printed).
