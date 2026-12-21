### `pg_temp.name` finds a temporary composite type or sequence

A standalone composite type or a sequence made in the session's temporary
schema is a temporary relation, as its `relpersistence` `t` says on
PostgreSQL, so `'pg_temp.c'::regclass` and `to_regclass('pg_temp.c')`
now find it instead of answering 42P01 or NULL.

#### Fixed

- Fixes RP-1696 (tests/backlog/test_rp_found_rp1370.py::test_temp_composite_regclass)
- A temporary sequence is found through `pg_temp` too (tests/backlog/test_rp_found_rp1370.py::test_temp_sequence_regclass)
