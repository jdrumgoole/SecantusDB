### Rust PostgreSQL server: a SERIALIZABLE scan of a vacuumed or analysed table locks what it reads

A SERIALIZABLE transaction could fail with a 40001 PostgreSQL does not raise,
from the moment VACUUM or ANALYZE measured a table it read. Autovacuum does
both by itself, so the failures came and went with its timing. The scan could
not be priced any more, so it locked the whole table, and a write of any
other row conflicted.

#### Fixed

- A table with a column of a type whose row width EXPLAIN does not model
  (`numeric`, `jsonb`, `json`, `inet`, `varbit`, `tsvector`, a range, `xml`,
  most arrays) had every scan lock all of it once measured, a primary key
  lookup included. So did an analysed table with extended statistics. The
  scan is now priced from the table's own heap. A table already measured by
  an earlier version needs nothing done to it. Fixes RP-1514
  (tests/backlog/test_rp_1514.py::test_a_key_lookup_in_a_measured_table_locks_its_row).
- A GIN scan (`@>`, `<@`, `&&`) of an analysed array column is priced with
  `arraycontsel` over the column's element statistics, and locks its pages.
  ANALYZE now records element statistics for arrays of `bytea`, `uuid`,
  `macaddr`, `macaddr8`, `inet`, `cidr`, the date and time types, `interval`
  and `numeric` too (`bit`, `varbit` and `money` have none, as in
  PostgreSQL: they have no hash function). `pg_stats` does not show them
  yet. Also fixes RP-1514
  (tests/backlog/test_rp_1514.py::test_a_gin_scan_of_a_measured_table_locks_its_pages,
  tests/backlog/test_rp_1514.py::test_element_statistics_choose_the_scan).
- EXPLAIN of `@>`, `<@`, `&&` or `= ANY (column)` on an array column of a
  table vacuumed but never analysed printed `cost=0.00..0.00 rows=0`. It now
  prints PostgreSQL's default estimate. Fixes RP-1519
  (tests/backlog/test_rp_1514.py::test_an_array_qual_of_a_vacuumed_table_is_estimated).
- A VACUUM that found no dead row skipped a GIN index. It now moves the
  index's pending list into its tree and counts its statistics afresh, as
  `ginvacuumcleanup` does, and a page that splits keeps its predicate locks
  on both halves. Fixes RP-1520
  (tests/backlog/test_rp_1514.py::test_vacuum_with_nothing_dead_cleans_a_gin_index_up).
