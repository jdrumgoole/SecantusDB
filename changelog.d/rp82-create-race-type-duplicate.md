### Rust PG server: a CREATE TABLE that waited out another's of the same name is always the duplicate key

#### Fixed

- Two transactions creating one table name: the second waits for the first
  and, when the first commits, fails as PostgreSQL 15's does, with 23505 on
  `pg_type_typname_nsp_index`. Running its checks again after the wait,
  this server sometimes found the name taken first as the table's row type
  and answered 42710 ("type ... already exists"). PostgreSQL's checks ran
  before the wait, and what fails after it is the row type's index entry,
  so the same name taken either way is now that 23505. Seen on PR #3541's
  and #3561's CI runs
  (`tests/backlog/test_rp_batch82.py::test_a_second_create_table_waits_then_is_a_duplicate[block]`).
