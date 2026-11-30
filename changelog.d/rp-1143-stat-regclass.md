### A `pg_stat_get_*` function given a regclass reads the relation's counts

On the Rust PostgreSQL server, `pg_stat_get_numscans('pg_class'::regclass)`
and the other `pg_stat_*` functions with an `oid` parameter now answer for
the relation a regclass names, as PostgreSQL 15.20 does through its implicit
binary-coercible cast, instead of NULL for every system catalog.

#### Fixed

- A regclass argument to a `pg_stat_*` function reached it as the
  relation's name, which the function resolved only for a user relation:
  a catalog's counters (`pg_stat_get_numscans('pg_class'::regclass)`,
  `pg_stat_get_tuples_returned`, the reset functions) read NULL. The
  function now takes the regclass's oid as it stands.
- Fixes RP-1143 (`tests/backlog/test_rp_catalog_reads.py::test_a_stat_function_takes_a_regclass`).
  Files RP-1318: a stats snapshot outlives its transaction once the session
  has run `CREATE FUNCTION`, so a counter reset is not seen. Files RP-1319:
  an unknown literal given an `oid` parameter is not read by `oidin`
  (22P02), and a `text` argument to `pg_stat_get_numscans` is not 42883.
