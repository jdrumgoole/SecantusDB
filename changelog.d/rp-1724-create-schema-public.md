### `CREATE SCHEMA public` is 42P06, as on PostgreSQL

The Rust PostgreSQL server looked for an existing schema only in its own
schema catalog, where the schemas initdb makes have no row, so `CREATE
SCHEMA public` made a second one.

#### Fixed

- `CREATE SCHEMA` sees `public` and the other built-in schemas: a bare
  CREATE is 42P06 `schema "public" already exists`, and `IF NOT EXISTS`
  does nothing but send PostgreSQL's `already exists, skipping` notice
  (which it now sends for any existing schema).

Fixes RP-1724 (tests/backlog/test_rp_found_rp1418.py::test_the_public_schema_exists_to_create_schema)
