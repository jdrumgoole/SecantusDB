### Rust PostgreSQL server: `ALTER TABLE ... SET SCHEMA` moves a relation, and a renamed table keeps what hangs off it

`ALTER TABLE`, `ALTER VIEW`, `ALTER SEQUENCE`, `ALTER MATERIALIZED VIEW`
and `ALTER FOREIGN TABLE ... SET SCHEMA` now move the relation into another
schema, as PostgreSQL 15's `AlterTableNamespace` does, where every one of
them was refused with 0A000.

#### Added

- `ALTER ... [IF EXISTS] name SET SCHEMA s` for tables, views, sequences,
  materialized views and foreign tables. A table moves with its row type,
  indexes and owned sequences; a view reading it follows. The checks come in
  PostgreSQL's order: the statement's kind against the relation's (42809, a
  composite type and an index refused with their hints), an owned sequence
  (0A000), both schemas (3F000), a temporary relation or schema (0A000), then
  each name the move takes into the target schema -- the relation's (42P07),
  its row type's (42710), its indexes' and its owned sequences' (42P07) --
  before anything moves. A move into the schema the relation is in does
  nothing. A move into `pg_catalog` is refused by name (RP-1853).

#### Fixed

- `ALTER TABLE ... RENAME TO` left behind what PostgreSQL keeps by the
  table's oid: a foreign key referencing the table (its own included) still
  named the old table, so an insert into the referencing table failed with
  42P01; its triggers stopped firing, and its rules, statistics objects,
  inheritance children and owned sequences still named the old table (so
  `DROP TABLE` left the owned sequence behind). Each now follows the rename,
  and the move.
- Fixes RP-1376 (`tests/backlog/test_rp_found_rp1220.py::test_alter_table_set_schema`,
  `tests/backlog/test_rp_found_rp1376.py::test_set_schema_checks_as_alter_table_namespace`,
  `test_set_schema_moves_a_relation_and_what_it_owns`).
- Fixes RP-1850 (`tests/backlog/test_rp_found_rp1376.py::test_rename_carries_what_hangs_off_the_table`).
  Files RP-1851 (an unnamed UNIQUE constraint's index named with its
  table's schema), RP-1852 (a PL/pgSQL assignment written with `=` assigns
  the comparison) and RP-1853.
