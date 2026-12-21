### A statement a function runs locks what it reads

A PL/pgSQL or SQL function's statements now take the table locks the
client's own statements take: ACCESS SHARE on what they read, ROW
EXCLUSIVE on the partitioned table a write names, and the DDL modes. A
read through a view locks each table under the view too, as PostgreSQL's
rewriter does. A DROP or ALTER of a table a function or view read now
waits for the reader (55P03 under `lock_timeout`), where it went ahead.

#### Fixed

- Fixes RP-1773 (tests/backlog/test_rp_found_rp860.py::test_a_statement_a_function_runs_locks_what_it_reads)
