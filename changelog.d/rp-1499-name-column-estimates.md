### EXPLAIN prices an equality on a column with many repeating string values

The Rust PostgreSQL server's planner now estimates `col = 'x'` (and `<>`)
on a `name` column, or a text column in a collation that compares by
bytes, even when more distinct values repeat than ANALYZE's
most-common-values list holds. Before, such a comparison left the whole
plan unpriced (`cost=0.00..0.00 rows=0`), and an indexed equality ANDed
with a filter was shown as a Seq Scan where PostgreSQL 15 chooses a
Bitmap Heap Scan. A `name` index is also now sized as PostgreSQL sizes
it, and a `name` column's `IN` list is printed as one folded array
constant.

#### Fixed

- `secantus-pgplan` `colstats::Column::eq_sel`: the most common values a
  column with more repeating values than the list holds keeps are known
  when its keys order as ANALYZE sorted them (`ordered`, as well as
  `numeric`), so `var_eq_const` reads them. The planner prices the scan
  and picks the index (15.20: `Bitmap Heap Scan ... cost=4.35..24.30`).
- `secantus-pg` B-tree model: a `name` key column's index tuple holds a
  `cstring`, its bytes and a NUL, as `name_ops`' `opckeytype` says, not
  the 64-byte `name`; an INCLUDE column keeps its own type. A `name`
  index's `relpages` and `pg_relation_size` are 15.20's.
- `secantus-pgplan` ruleutils: a `name` column's `IN` list folds to
  `'{n1,n2}'::name[]`, each member as `namein` keeps it (at most 63
  bytes, clipped at a character boundary).

Fixes RP-1499 (tests/backlog/test_rp_found_rp1070.py::test_explain_prices_an_indexed_name_column, tests/backlog/test_rp_found_rp1070.py::test_a_name_index_keeps_cstring_keys)
Fixes RP-1803 (tests/backlog/test_rp_found_rp1070.py::test_explain_folds_a_name_in_list)

Filed RP-1804: an indexed `= ANY` of an array prints its condition as a
Filter.
