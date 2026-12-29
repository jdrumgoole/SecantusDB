### A database-wide VACUUM or ANALYZE takes each catalog in a transaction of its own

The Rust PostgreSQL server's bare `VACUUM` and `ANALYZE` now treat
PostgreSQL's own tables as `get_all_vacuum_rels` does: every table,
materialized view and partitioned table in `pg_class`, in `pg_class`'s
order, is a relation of the command with its own transaction (and, for
VACUUM, one more for its toast table), its statistics written under that
transaction's xid. The catalogs were all analysed in the command's last
transaction, so the DEBUG5 trace counted 18 transactions where PostgreSQL
15.20 counts 89.

#### Fixed

- Fixes RP-1741 (tests/backlog/test_rp_found_rp1230.py::test_a_database_wide_analyze_traces_a_transaction_for_each_catalog)
