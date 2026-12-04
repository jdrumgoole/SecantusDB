### Rust PG server: a session woken from a wait sees the catalog its waker committed

A transaction block's end now moves the catalog version before it releases
its locks and wakes the sessions waiting on its rows, as PostgreSQL's
`CommitTransaction` sends its invalidations (`AtEOXact_Inval`) before
`ProcReleaseLocks`.

#### Fixed

- A second `CREATE TABLE` of a name another block was creating waited for
  that block and then, when it committed, could answer 42710 ("type ...
  already exists") instead of PostgreSQL's 23505 on
  `pg_type_typname_nsp_index`: woken before the catalog version moved, it
  read the table definitions as they were and its new row type's name as it
  is. Seen on PR #3541's CI run 47314281704
  (`tests/backlog/test_rp_batch82.py::test_a_second_create_table_waits_then_is_a_duplicate[block]`).
