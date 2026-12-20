### A view of `information_schema` is read by its bare name on the search path

With `information_schema` on the `search_path`, the Rust PostgreSQL server
now finds its views by their bare names (`select * from tables`), in the
path's order against user relations of the same name, as PostgreSQL does.

#### Fixed

- `set search_path = information_schema` followed by `select ... from
  tables` was 42P01 `relation "tables" does not exist`; a `public.tables`
  earlier on the path still wins.
  Fixes RP-1875 (tests/backlog/test_rp_found_rp1394.py::test_information_schema_view_by_bare_name)
