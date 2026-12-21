### Rust PG server: ALTER COLUMN TYPE and CREATE TYPE AS refuse a shell type

A shell type is refused as PostgreSQL refuses it wherever a column or
attribute names one, not only in CREATE TABLE.

#### Fixed

- `alter table t alter column a type s.sh` over a shell type was 42804
  "cannot be cast automatically", and `create type s.co as (a s.sh)`
  succeeded; both are now 42704 `type "s.sh" is only a shell` (and
  `type "s.sh[]" does not exist` for its array), with no position, as
  `ATPrepAlterColumnType` and `DefineCompositeType` give it.

Fixes RP-1869 (tests/backlog/test_rp_found_rp1380.py::test_shell_type_refused_by_alter_column_type_and_composite)
