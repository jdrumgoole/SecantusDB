### Rust PG server: DDL on a system catalog is refused

`ALTER TABLE`, `DROP TABLE`, `TRUNCATE`, `CREATE INDEX`, `CREATE POLICY`
and `CREATE STATISTICS` on a system catalog such as `pg_class` now answer
PostgreSQL's 42501 `permission denied: "pg_class" is a system catalog`,
for a superuser too, after the owner check, as PostgreSQL's lookup
callbacks do. Each was accepted before; `DROP TABLE pg_class` answered
its command tag.

#### Fixed

Fixes RP-1656 (tests/backlog/test_rp_found_rp1362.py::test_ddl_on_a_system_catalog_refused)
