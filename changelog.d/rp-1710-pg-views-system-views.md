### `pg_views` lists the system views

The Rust PostgreSQL server's `pg_views` now has a row for each of the 140
views `initdb` makes in `pg_catalog` and `information_schema`, as
PostgreSQL 15 does, owned by the bootstrap superuser and defined as
`pg_get_viewdef` prints them. Before, it listed only the database's own
views.

#### Fixed

- Fixes RP-1710 (tests/backlog/test_rp_found_rp798.py::test_pg_views_lists_the_system_views)
