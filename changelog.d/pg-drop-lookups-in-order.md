### Rust PG server: a DROP reports its missing names in the statement's order

A `DROP TABLE` / `VIEW` / `SEQUENCE` / `MATERIALIZED VIEW` / `INDEX` /
`TYPE` / `DOMAIN` of several names looks each one up in turn, as
PostgreSQL's `RemoveRelations` and `RemoveObjects` do, so the notices of
the names it skips, and the error of the first one missing, come in the
order the statement names them.

#### Fixed

- A name the planner found missing was reported out of turn: a `public`
  relation or type with `public` off the search path, and a relation or
  index under a schema that does not exist. Under IF EXISTS its notice
  came after every other name's (`drop table if exists s.nosuch, pt`
  sent `table "pt" does not exist, skipping` second, PostgreSQL 15.20
  first), and without IF EXISTS it was the error even when an earlier
  name was missing too (`drop table s.nosuch, pt` was `table "pt" does
  not exist`, PostgreSQL's is `table "nosuch" does not exist`). Such a
  name now stays in the statement under a key nothing is stored under, so
  the server's own in-order lookup reports it, the DEBUG1 report of a
  missing schema's relation included.
- Fixes RP-1371 (`tests/backlog/test_rp_found_rp1219.py::test_drop_if_exists_notices_in_order`,
  `test_drop_lookups_in_statement_order`).
- Fixes RP-1830 (`tests/backlog/test_rp_found_rp1219.py::test_drop_missing_schema_in_order`).
