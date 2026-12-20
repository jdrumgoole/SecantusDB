### Rust PG server: a policy and the row-security flag follow their table

A table's row-level security policies, and its `relrowsecurity` flag,
were kept by the table's name, so `DROP TABLE` left them behind for the
next table of that name and `ALTER TABLE ... RENAME` left them on the old
name. PostgreSQL keeps both by the table's oid; they now go with a dropped
table and follow a renamed one (including `SET SCHEMA`).

#### Fixed

- Fixes RP-1680 (tests/backlog/test_rp_found_rp1369.py::test_policy_follows_its_table,
  tests/backlog/test_rp_found_rp1369.py::test_row_security_follows_its_table)
