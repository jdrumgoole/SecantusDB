### EXPLAIN VERBOSE of a FROM function prints its schema, Output and Function Call

`EXPLAIN (VERBOSE)` of a query over a function in FROM printed `Function
Scan on generate_series` and nothing under it. The PostgreSQL server now
prints it as PostgreSQL does: the relation named by its schema
(`pg_catalog.generate_series`, or `public.f` for a user function), its
target list, its `Function Call`, and its Filter qualified by the
relation's name. The result's columns are the function's OUT columns, or
one column named by the alias or the function, renamed by an alias's
column list. An aggregate over a `generate_series` reads the Function Scan
itself under VERBOSE too, as it already did in a plain EXPLAIN.

#### Fixed

- Fixes RP-2064 (`tests/backlog/test_rp_target_initplans.py::test_verbose_function_scan`,
  `tests/backlog/test_rp_function_verbose.py`).
