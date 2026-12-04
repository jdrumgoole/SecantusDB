### Rust PostgreSQL server: a catalog function's lookup by name fails as PostgreSQL's does

A catalog function given the name of a database, role or relation that does
not exist now raises PostgreSQL's error without a cursor position, because
PostgreSQL looks the name up while the function runs, not while the
statement is analysed. `pg_database_size` of a missing database now raises
an error instead of returning a size.

#### Fixed

- `pg_database_size('nosuchdb')` is 3D000 `database "nosuchdb" does not
  exist`, as on PostgreSQL 15.20; it answered a size. `pg_database_size(oid)`
  answers NULL for an oid no database has, and a NULL argument answers
  NULL; both answered a size.
- `pg_has_role('nosuch', 'member')`, `has_table_privilege('nosuch',
  'select')` (and its three-argument form, `has_column_privilege`) and
  `pg_get_viewdef('nosuch')` raise their 42704 / 42P01 / 3F000 with no
  position, as `get_role_oid` and `RangeVarGetRelid` do at run time. They
  pointed at the literal. A `'nosuch'::regclass` argument is still placed
  at the literal, where `regclassin` reports it.

Fixes RP-1536 (tests/backlog/test_rp_oid_literal.py::test_a_missing_object_named_to_a_catalog_function, tests/backlog/test_rp_oid_literal.py::test_a_name_looked_up_as_the_function_runs_has_no_position)
