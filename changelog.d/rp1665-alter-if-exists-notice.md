### `ALTER ... IF EXISTS` of a missing relation sends PostgreSQL's notice

The Rust PostgreSQL server now sends `relation "x" does not exist, skipping`
when `ALTER TABLE`, `ALTER FOREIGN TABLE` (any action, `RENAME TO` and
`RENAME COLUMN` included) or `ALTER SEQUENCE` names a missing relation with
`IF EXISTS`, the name without its schema, as PostgreSQL 15 does. It sent
nothing before.

#### Fixed

- Fixes RP-1665 (tests/backlog/test_rp_found_rp1363.py::test_alter_if_exists_notice)
