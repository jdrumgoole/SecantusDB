### `has_table_privilege` on a system catalog answers from its ACL

The Rust PostgreSQL server answered `has_table_privilege` true for every
`pg_catalog` relation, whatever the role or privilege. It now asks the
catalog's ACL, as PostgreSQL does: PUBLIC's SELECT on `pg_class` (until it is
revoked), none on `pg_authid`, no INSERT without a grant, and an unknown role
is 42704.

#### Fixed

- Fixes RP-1923 (tests/backlog/test_rp_found_rp1222.py::test_has_table_privilege_on_catalog)
