### A by-name DDL statement on a missing schema reports the schema

PostgreSQL's `RangeVarGetRelid` looks the schema up before the relation, so
`alter table nosch.t add column z int` and its kin name the missing schema.

#### Fixed

- `ALTER TABLE`, `ALTER TYPE ... ADD / RENAME ATTRIBUTE`, `ALTER TABLE ...
  RENAME`, `ALTER SEQUENCE` and `CREATE POLICY` on a relation in a schema
  that does not exist are now 3F000 `schema "nosch" does not exist` with no
  position, as on PostgreSQL 15, instead of 42P01. Under `IF EXISTS` the
  relation is still skipped with its notice.

Fixes RP-1683 (tests/backlog/test_rp_found_rp1369.py::test_by_name_statement_of_a_missing_schema)
