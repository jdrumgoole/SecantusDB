### Rust PostgreSQL server: one snapshot per statement, and joins read by key

A statement that named several tables read them at different moments while other
sessions committed, so `NOT EXISTS`, `NOT IN` and views over them could return
rows no snapshot held. A statement now reads every table at one moment, as
PostgreSQL's does.

#### Fixed

- A `SELECT` outside a transaction block reads its tables, its sub-selects, a
  view's tables, partitions and inheritance children with one snapshot, and so
  does each statement of a `READ COMMITTED` block
  (`tests/test_rust_pg_statement_snapshot.py`).
- The planner no longer reads a whole table to find a column's extremes when it
  prices an index scan.

#### Changed

- A join of a large table with a side its own `WHERE` leaves small reads the
  large table's rows through an index on the join columns, not the whole table
  (`tools/probes/pg_corpora/joins_by_key.sql`, recorded from PostgreSQL 15).
