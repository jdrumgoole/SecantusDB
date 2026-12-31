### Rust PG server: a transaction block's DDL no longer re-reads the whole catalog per statement

Every catalog-changing statement moves the shared catalog version, inside a
block too, with nothing committed. The committed table definitions were then
copied into a new list, and the type catalog re-read and re-decoded through
the block's transaction, at each of the block's statements, so a `CREATE
TABLE` late in a block still grew with the schema (RP-1765's residue: on CI's
runner 0.77 ms more at 400 tables, ten runs, three over the test's bound).

#### Fixed

- A version move with no committed change to the table catalog keeps the
  previous read, as PostgreSQL's relcache keeps every entry no invalidation
  names; a block that has not written a type-catalog collection reads it as
  committed, patched by what commits changed. Ten runs on CI's runner: 0.24 ms
  more at 400 tables (`tests/backlog/test_rp_catalog_latency.py::test_a_create_table_in_a_block_costs_the_same_at_1600_tables`).
