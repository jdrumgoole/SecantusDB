### Rust PostgreSQL server: MERGE and CREATE TABLE (LIKE) find a table outside `public`

Two statements that named a table in another schema answered 42P01
`relation ... does not exist`. Both were fixed by RP-1363's change to how a
statement resolves the table it names, and are closed here.

#### Fixed

- `MERGE INTO s.t ...`, and `MERGE INTO t ...` with `s` on the
  `search_path`, find the target as PostgreSQL does. Fixes RP-1460
  (tests/backlog/test_rp_found_rp860.py::test_merge_finds_a_target_in_any_schema).
- `CREATE TABLE ... (LIKE s.src)`, and `(LIKE src)` with `s` on the
  `search_path`, copy the table's columns as PostgreSQL does. Fixes RP-1563
  (tests/backlog/test_rp_found_rp1340.py::test_like_resolves_a_schema).
