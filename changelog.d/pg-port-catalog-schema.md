### EXPLAIN VERBOSE names a system catalog's schema pg_catalog

`explain (costs off, verbose) select relname from pg_class` printed `Seq Scan
on public.pg_class`; PostgreSQL 15.20 prints `Seq Scan on pg_catalog.pg_class`,
and its JSON form's `Schema` is `pg_catalog`.

#### Fixed

- A scan of a system catalog names its schema `pg_catalog` under VERBOSE,
  in every format.

Fixes RP-2007
(`tests/backlog/test_rp_explain_costs.py::test_plan[verbose names a catalog's schema pg_catalog]`).
