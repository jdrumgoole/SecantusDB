### Every system view's definition prints as PostgreSQL's does

On the Rust PostgreSQL server `pg_get_viewdef` now answers for all 140
views of `pg_catalog` and `information_schema`. Eleven were NULL, among
them `key_column_usage`, `pg_policies` and `pg_stats_ext`. Each matches
PostgreSQL 15.20 exactly in the plain, pretty and wrapped forms.

PostgreSQL prints a view from the analysed query its rule stores. The
server already builds those queries for `pg_rewrite`, and now prints a
system view from them with a port of `ruleutils.c`'s `get_query_def`, in
place of printing the view's SQL and working out its types again. What is
qualified follows the session: with `information_schema` on the
`search_path` its names print bare, and a table that a temporary one hides
is qualified.

#### Fixed

- `secantus-pgplan`: `nodetostring::deparse` ports `get_query_def` for
  SELECT: the alias choice, the clauses, the expressions and
  `generate_relation_name` and its kin. A constant or node it does not
  print is an error, not an approximate text. User views are still printed
  by `ruleutils`.
- `secantus-pg`: the executor answers `pg_get_viewdef`, so a definition is
  printed when a statement asks for it, over the catalog as that statement
  sees it. Its `text` form resolves the name as a `regclass` does: a
  qualified or quoted name is found, and one that names nothing is 42P01
  or 3F000, where it was NULL.
  Fixes RP-798
  (tests/backlog/test_rp_found_rp782.py::test_pg_get_viewdef_of_the_remaining_system_views,
  tests/backlog/test_rp_found_rp798.py::test_every_system_views_definition)
- `secantus-pgplan`: a `CREATE VIEW` type error names `"char"`, where it
  said `character` (`VALUES types "char" and integer cannot be matched`).
  Fixes RP-1713
  (tests/backlog/test_rp_found_rp798.py::test_a_char_is_named_in_a_views_type_error)
