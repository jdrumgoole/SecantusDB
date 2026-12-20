### Rust PG server: a composite type answers as the relation it is

A standalone composite type is a relation of kind `c` in PostgreSQL, and
statements that name a relation now find it as one instead of reporting it
missing.

#### Fixed

- `ALTER TABLE c RENAME COLUMN` renames a composite type's attribute, and
  `ALTER TYPE t RENAME ATTRIBUTE` renames a table's column, as `renameatt`
  takes either; `CREATE TABLE k (LIKE c)` copies a composite's attributes.
- `TRUNCATE c`, `COMMENT ON TABLE c` and `CREATE POLICY ... ON c` are 42809
  `"c" is not a table`, `ALTER SEQUENCE c` (or of any other non-sequence
  relation) `"c" is not a sequence`, and `ALTER TABLE c RENAME TO` and
  `GRANT ... ON c` `"c" is a composite type`, where they were 42P01.
- `CLUSTER` and `REINDEX TABLE` of a composite type, a view or a
  sequence are 42809 `is not a table or materialized view`, `CREATE
  TRIGGER` on a composite type 42809 `is a composite type`, and `VACUUM` /
  `ANALYZE` pass such a relation over with PostgreSQL's WARNING.
- `ALTER TYPE v ADD ATTRIBUTE` of a view is 42809 `"v" is not a composite
  type`, and `ADD ATTRIBUTE`'s missing type is reported at the type.

Fixes RP-1682 (tests/backlog/test_rp_found_rp1369.py::test_composite_type_as_a_relation,
tests/backlog/test_rp_found_rp1369.py::test_composite_type_as_a_relation_more)
