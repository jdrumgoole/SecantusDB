### Rust PG server: a PL/pgSQL TABLE column of an array type holds an array

In a PL/pgSQL function declared `returns table (x int[])`, assigning
`x := '{1,2}'` failed with `invalid input syntax for type integer`
(22P02): the column was typed as its element. PostgreSQL 15.20 returns
`{1,2}`.

#### Fixed

- The parsed function body drops an array parameter's `[]`, and a call
  restored the declared type only for the parameters it binds: its
  inputs, and OUT parameters. A TABLE column now takes its position, and
  its declared type, as an OUT parameter does. Fixes RP-1474
  (`tests/backlog/test_rp_found_rp1233.py::test_an_array_table_column`).
