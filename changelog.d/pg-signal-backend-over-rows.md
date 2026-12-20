### `pg_terminate_backend` and `pg_cancel_backend` work over rows and inside expressions

The Rust PostgreSQL server answered these only as a bare, FROM-less
select-list call; the idiomatic `select pg_terminate_backend(pid) from
pg_stat_activity where ...` and a call inside an expression were 0A000.
They now reach the executor's proc array from any expression, once per row.

#### Fixed

- Fixes RP-2006 (tests/backlog/test_rp_catalog_reads.py::test_a_signal_function_over_rows)
