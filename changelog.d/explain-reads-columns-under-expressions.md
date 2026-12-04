### EXPLAIN of a join reads a column inside a field selection, a subscript or an aggregate's FILTER

On the Rust PostgreSQL server, EXPLAIN of a LEFT JOIN whose nullable side
was read only inside a field selection (`(s.b::box2).w`), a subscript
(`s.ar[1]`), an `ARRAY[...]`, an aggregate's `FILTER` or `ORDER BY`, or a
window's `PARTITION BY` failed with 42P01 `missing FROM-clause
entry for table "s"`, where PostgreSQL 15.20 prints the plan. The statement
itself ran and answered correctly. Join removal judged the side unread
because the parse-tree walker it uses (`nodes()`, in the `pg_query` fork)
did not descend into those expressions. It now walks them as PostgreSQL's
`raw_expression_tree_walker` does, along with an `IN`/`ANY` sublink's test
expression, for every caller. EXPLAIN also prints a field selection over a
user composite type (`Filter: (((s.b)::box2).w > 0)`, `Sort Key:
(((s.b)::box2).w)`) where it printed `(...)` or dropped the Filter, and a
window's Sort Key over a join names the column (`s.b`) where it printed the
relation alone (`s`).

#### Fixed

- EXPLAIN of a join no longer fails with 42P01 when a column of its nullable
  side is read only inside an expression the walker skipped. Fixes RP-1429
  (tests/backlog/test_rp_nonnullable.py::test_explain_of_a_user_casts_field,
  tests/backlog/test_rp_nonnullable.py::test_explain_reads_a_column_under_an_expression).
- A window's Sort Key over a join prints `alias.column`. Fixes RP-1973
  (tests/backlog/test_rp_nonnullable.py::test_a_windows_sort_key_over_a_join).
- `pg_get_viewdef` of a view selecting a composite column's field qualifies
  the column (`(t.c).a`), where it printed the field as written. Fixes
  RP-1606 (tests/backlog/test_rp_found_rp1352.py::test_pg_get_viewdef_of_a_composite_field).
