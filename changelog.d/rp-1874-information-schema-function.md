### A function made in `information_schema` answers to its qualified name

The Rust PostgreSQL server dropped the `information_schema.` qualifier from
every routine name, as though that schema held only built-ins, so a user
function created there was 42883 when called or dropped by its qualified
name. The qualifier is now kept for any name other than the schema's own
`_pg_*` helpers, as PostgreSQL does.

#### Fixed

- `select information_schema.f()` and `drop function information_schema.f()`
  reach a function created in `information_schema`.

Fixes RP-1874 (tests/backlog/test_rp_found_rp1394.py::test_information_schema_function_by_qualified_name)
