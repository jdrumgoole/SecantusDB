### A sequence keeps its persistence

The Rust PostgreSQL server now records `CREATE UNLOGGED SEQUENCE`, and
`pg_class.relpersistence` reports `t` for a temporary sequence and `u` for an
unlogged one, as PostgreSQL does. An unlogged sequence's `nextval` no longer
takes a transaction id.

#### Fixed

- Fixes RP-1715 (tests/backlog/test_rp_found_rp1418.py::test_a_sequence_keeps_its_persistence)
