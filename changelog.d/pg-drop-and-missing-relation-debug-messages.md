### Rust PG server: a DROP says what goes with it, and a missing relation is reported, at DEBUG

With `client_min_messages` at `debug2`, PostgreSQL tells a client every
object a DROP takes along by an automatic or internal dependency: `drop
auto-cascades to type t`, `... to type t[]`, `... to index t_pkey`. At
`debug1` it reports a relation a lookup did not find, `relation "x" does not
exist`, ahead of the error or the `skipping` notice that follows.
`secantusd-pg` sent neither. It now walks `pg_depend` as PostgreSQL's
`findDependentObjects` does and reports the result as
`reportDependentObjects` does, and sends `RangeVarGetRelidExtended`'s
report for a query's relations and a DROP's.

#### Fixed

- `DROP TABLE`, `VIEW`, `MATERIALIZED VIEW`, `INDEX`, `SEQUENCE`, `TYPE`,
  `DOMAIN` and `SCHEMA`, and `ALTER TABLE ... DROP COLUMN` / `DROP
  CONSTRAINT`, send `drop auto-cascades to X` at DEBUG2 for each object
  that goes with the ones named, in PostgreSQL's order: the last object
  named first, each object ahead of what depends on it, by oid. A DROP of
  several objects, or one that drops others as part of itself (a schema's
  tables, a materialized view's relation), reports once.
- A query naming a relation that does not exist, and a DROP of one, send
  `relation "x" does not exist` at DEBUG1 under SQLSTATE 42P01, with the
  error's position for a query. A `regclass` literal and `ALTER TABLE`
  send none, as on PostgreSQL.

Fixes part of RP-1420
(tests/backlog/test_rp_found_rp1230.py::test_the_backends_other_debug_messages,
tests/backlog/test_rp_found_rp1230.py::test_a_drop_reports_what_goes_with_it,
tests/backlog/test_rp_found_rp1230.py::test_a_lookup_that_may_miss_reports_the_relation).
The item stays open for the DEBUG messages still missing; RP-1739 and
RP-1740 were filed.
