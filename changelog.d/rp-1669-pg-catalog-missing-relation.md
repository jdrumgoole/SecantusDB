### A missing `pg_catalog.` relation is named as written

`select * from pg_catalog.nosuch` now fails as PostgreSQL 15 does: 42P01
`relation "pg_catalog.nosuch" does not exist` at position 15, instead of
naming the bare `"nosuch"` at a later position.

#### Fixed

- A `pg_catalog`-qualified relation PostgreSQL does not have is keyed by
  the name as written, as a missing `public.` one already was.
  Fixes RP-1669 (tests/backlog/test_rp_found_rp1363.py::test_pg_catalog_qualified_missing_relation)
