### Rust PG server: a user aggregate lives in its schema

`CREATE AGGREGATE s.agg(...)` used to store the aggregate by its bare name,
so `'s.agg'::regproc` was 42883 and the aggregate outlived `DROP SCHEMA s
CASCADE` (making it again was 42723). It now keeps its schema, as
`pg_proc` does.

#### Fixed

- A schema-qualified aggregate is found by `regproc`, reports its schema in
  `pg_proc.pronamespace`, and is dropped (and named in the dependency list)
  by `DROP SCHEMA ... CASCADE`. Part of RP-2002
  (tests/backlog/test_rp_aggregate_states.py::test_a_user_aggregate_lives_in_its_schema);
  the dependency on the state and final functions stays open.
