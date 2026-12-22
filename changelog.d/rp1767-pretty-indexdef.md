### `pg_get_indexdef(index, 0, true)` prints keys and predicates as PostgreSQL does

The pretty form of an index definition, which psql's `\d` lists, now prints
each expression key and a partial index's WHERE as PostgreSQL 15.20 does.

#### Fixed

- `pg_get_indexdef(oid, 0, true)` printed an expression key in the plain
  form's two pairs of parentheses (`(((10 / (a - 1))))`) and a predicate in
  its own (`WHERE (a > 1)`); it now prints `((10 / (a - 1)))`, `(c::text)`
  and `WHERE a > 1`.
- A parenthesised COLLATE key, `CREATE INDEX ... ((b COLLATE "C")
  text_pattern_ops)`, is a column key with that collation, as
  `transformIndexStmt` makes it: it kept no operator class and printed as an
  expression `((b COLLATE "C"))`; it now prints `b COLLATE "C"
  text_pattern_ops`.

Fixes RP-1767 (tests/backlog/test_rp_found_rp1454.py::test_pretty_indexdef_prints_an_operator_key_once_parenthesised)
