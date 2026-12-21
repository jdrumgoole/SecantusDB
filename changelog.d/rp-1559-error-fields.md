### Rust PG server: a 23505 from MERGE, PL/pgSQL or an index build names its table and constraint

A unique violation raised through MERGE or a `DO` block, and the
`could not create unique index` of `CREATE UNIQUE INDEX`, `ADD UNIQUE` and
`ADD PRIMARY KEY`, now carry the schema, table and constraint fields as
PostgreSQL 15 sends them.

#### Fixed

- The interpreter's error (`PlError`) keeps the schema, table, column,
  datatype and constraint fields of a SQL error crossing it, and an index
  build's duplicate-key error names its table and the index
  (`errtableconstraint`).

Fixes RP-1559 (tests/backlog/test_rp_found_rp1340.py::test_a_violation_through_merge_or_plpgsql_keeps_its_fields, tests/backlog/test_rp_found_rp1340.py::test_an_index_builds_violation_names_its_index)
