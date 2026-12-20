### Rust PG server: `CREATE RULE` and `DROP RULE` find PostgreSQL's own relations and rules

A rule can name `information_schema`'s views, and a catalog's index or a
TOAST table is refused as PostgreSQL 15 refuses it, where each was 42P01.
The rules `initdb` makes on `pg_settings` are found by name: creating one
again is 42710, and `DROP RULE` drops it from `pg_rewrite`.

#### Fixed

- Fixes RP-1658 (tests/backlog/test_rp_found_rp1362.py::test_rule_on_postgresqls_own_relation)
