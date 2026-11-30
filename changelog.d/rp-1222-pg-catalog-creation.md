### Rust PG server: a `pg_catalog` written first on the path is where CREATE lands

An unqualified CREATE skipped `pg_catalog` wherever the search path had it.
It now lands in the first schema the path names, as PostgreSQL's
`recomputeNamespacePath` decides it, and `pg_catalog` is searched first for
a user's types and functions unless the path places it. No relation is
made there.

#### Fixed

- A type, domain or function created unqualified with `pg_catalog` first on
  the path is made in `pg_catalog`, and its bare name finds it on every
  path. It went to the next schema, or was 3F000. A built-in type's name is
  taken there (42710), and a role needs CREATE on `pg_catalog`.
  Fixes RP-1222
  (tests/backlog/test_rp_found_rp1085.py::test_explicit_pg_catalog_is_creation_namespace,
  tests/backlog/test_rp_found_rp1222.py::test_unqualified_types_land_in_pg_catalog).
- A type or function created as `pg_catalog.x` is found, bare or qualified,
  and a relation created there is 42501 `permission denied to create
  "pg_catalog.t"`: it was made in `public`. Fixes RP-1404
  (tests/backlog/test_rp_found_rp1222.py::test_qualified_objects_are_found).
- `SELECT ... INTO` makes its table where the path, the schema it names or
  TEMP says: it was always `public`. Fixes RP-1405
  (tests/backlog/test_rp_found_rp1222.py::test_select_into_follows_the_path).
- `current_schema()` and `current_schema` follow the search path, NULL when
  no schema on it exists: they were always `public`. Fixes RP-1406
  (tests/backlog/test_rp_found_rp1222.py::test_current_schema_follows_the_path).
- `invalid input value for enum` names a type the path reaches without its
  schema. Fixes RP-1407
  (tests/backlog/test_rp_found_rp1222.py::test_enum_input_error_names_a_visible_type_bare).
