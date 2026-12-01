### Rust PG server: a fresh database's `pg_depend` holds every dependency `initdb` records

`pg_depend` listed only `plpgsql`'s extension membership, 4 rows, where
`initdb` leaves 1831 and `pg_class` records that many. A fresh database now
holds all of them, in PostgreSQL's order: what the system views' and
`information_schema`'s rewrite rules read, their relations' row types and
schemas, the array types, `information_schema`'s functions and domain
constraints, the snowball text search objects, the TOAST tables and
`plpgsql`'s language on its handler functions. A query that follows
dependencies among the built-in objects gets PostgreSQL's answer, and a
first database-wide ANALYZE no longer finds the catalog changed.

The rows were dumped from a private PostgreSQL 15.20 cluster. A crate test
checks their six key columns, row by row, against the ones PostgreSQL
15.19's two `pg_depend` indexes hold.

#### Fixed

- `pg_depend` on a fresh database: `initdb`'s rows, ahead of the database's
  own.
  Fixes RP-1329 (tests/backlog/test_rp_catalog_reads.py::test_a_fresh_database_holds_initdbs_dependencies)
