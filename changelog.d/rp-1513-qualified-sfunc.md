### Rust PostgreSQL server: `CREATE AGGREGATE` takes a schema-qualified state or final function

`create aggregate s.sumsq(int) (sfunc = s.addsq, stype = int, initcond =
'0')` was refused 42883 for a function that exists; it is made, and runs,
as PostgreSQL 15.20 makes and runs it.

#### Fixed

- A schema-qualified `sfunc` or `finalfunc` (`s.addsq`) was read as a type
  name and then looked up by its bare name only, so `CREATE AGGREGATE`
  answered 42883 `function s.addsq(integer, integer) does not exist`. It is
  now the function of that name in that schema, and `pg_catalog.int4pl` is
  the built-in `int4pl`. `pg_aggregate.aggtransfn` / `aggfinalfn` name it,
  and `DROP FUNCTION` of it is 2BP01 while the aggregate depends on it.
- Fixes RP-1513 (`tests/backlog/test_rp_aggregate_states.py::test_create_aggregate_takes_a_qualified_state_function`,
  `test_a_qualified_state_or_final_function_is_a_dependency`). Files
  RP-2002: a user aggregate has no schema of its own, so `'s.agg'::regproc`
  is 42883 and `DROP SCHEMA s CASCADE` leaves the aggregate behind.
