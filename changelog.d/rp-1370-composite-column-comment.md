### Rust PG server: `COMMENT ON COLUMN` works on a composite type, and a comment on a sequence no longer makes a table

`COMMENT ON COLUMN c.a` now works when `c` is a composite type, as on
PostgreSQL, where such a type is a relation. `col_description` and
`pg_description` show the comment, which is kept by the attribute's number:
it stays when the attribute or the type is renamed or the type changes
schema, and goes when the attribute is dropped. Before, the statement was
42P01 `relation "c" does not exist`.

**`COMMENT ON TABLE q` or `COMMENT ON COLUMN q.last_value` of a sequence
damaged the catalog.** Each succeeded and recorded a table named `q` beside
the sequence, which stayed after the sequence, or the table that owned it,
was dropped. Both are now refused with 42809, as on PostgreSQL.

#### Fixed

- `secantus-pg`: `COMMENT ON COLUMN` finds a composite type's attribute. Its
  comment is in the type's catalog document, by `attnum`.
  Fixes RP-1370 (tests/backlog/test_rp_found_rp1219.py::test_comment_on_composite_column,
  tests/backlog/test_rp_found_rp1370.py::test_attribute_comment_follows_its_attribute,
  tests/backlog/test_rp_found_rp1370.py::test_attribute_comment_rolls_back).
- `secantus-pg`: `COMMENT ON TABLE`, `VIEW`, `MATERIALIZED VIEW` or
  `SEQUENCE` of a relation of another kind is 42809 (`"q" is not a table`),
  and `COMMENT ON COLUMN` of a sequence's column is 42809 `cannot set
  comment on relation "q"`. A view's or an index's columns are still 42P01
  (RP-1668), and so is a composite type named as a table (RP-1682).
  Fixes RP-1691 (tests/backlog/test_rp_found_rp1370.py::test_comment_on_a_relation_of_another_kind).
- `secantus-pg`: `COMMENT ON COLUMN`'s missing column (42703) has no
  position.
  Fixes RP-1692 (tests/backlog/test_rp_found_rp1370.py::test_missing_column_comment_has_no_position).
- Filed RP-1693: a composite type and its relation share one oid.
- Filed RP-1694: `COMMENT ON COLUMN`'s missing column does not name the
  relation as written, and a system column takes no comment.
- Filed RP-1695: a view's, materialized view's or sequence's comment is
  kept by its name, so it outlives a drop and is lost by a rename.
- Filed RP-1696: `'pg_temp.c'::regclass` of a temporary composite type is
  42P01.
- Filed RP-1697: a system catalog has no system columns.
