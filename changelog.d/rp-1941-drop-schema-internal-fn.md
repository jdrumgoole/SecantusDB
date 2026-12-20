### `DROP SCHEMA ... CASCADE` drops the schema's `language internal` functions

A `language internal` function created in a schema now records that schema,
so `pg_proc.pronamespace` names it and `DROP SCHEMA ... CASCADE` drops the
function with the schema, as PostgreSQL 15 does.

#### Fixed

- Fixes RP-1941 (tests/backlog/test_rp_found_rp1399.py::test_drop_schema_cascade_drops_its_internal_functions)
