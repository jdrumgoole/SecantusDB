### Rust PG server: ON UPDATE CASCADE re-keys a child's PRIMARY KEY

A cascade into a column of the referencing table's PRIMARY KEY failed with
XX000 (`would modify the immutable field '_id'`) and changed nothing.

#### Fixed

- `ON UPDATE CASCADE` (and SET NULL / SET DEFAULT) into a child's key
  column now re-keys the child's rows, as PostgreSQL 15 does, and the
  tables referencing the child take their own ON UPDATE action from it: a
  further cascade follows, a RESTRICT refuses the whole statement. A
  `bpchar` key keeps the value as written.

Fixes RP-1580 (tests/backlog/test_rp_found_rp1341.py::test_a_cascade_reaches_a_child_primary_key_column)
