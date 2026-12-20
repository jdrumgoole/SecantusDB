### A missing relation's error points at the mention PostgreSQL opened

The Rust PostgreSQL server placed a missing or wrong-kind relation's error
at the first token spelling its name. PostgreSQL points at the `RangeVar`
it was opening, and now so does this server.

#### Fixed

- `create table n as select * from n` is 42P01 at the query's `n`, not
  the table being made.
- `create table c (a int references nosuch, b int default
  nextval('nosuch'))` is 42P01 at the default's literal, which is analysed
  before the REFERENCES is looked up.
- `select * from public.comp` of a composite type is 42809 at `public`.
- A PL/pgSQL statement's missing relation (`do $$ begin insert into
  nosuch values (1); end $$`) carries the statement as its internal query
  and the relation's internal position, with no `SQL statement` frame.

Fixes RP-1670 (tests/backlog/test_rp_found_rp1363.py::test_relation_error_position,
tests/backlog/test_rp_found_rp1363.py::test_relation_error_position_in_plpgsql)
