### Rust PG server: a `char(n)` column is estimated from its statistics

`explain select b from t where c = 'x1' and b < 0` over an analysed table
with a `char(5)` PRIMARY KEY printed a Seq Scan at `cost=0.00..0.00
rows=0 width=0`, and the `=` alone an unpriced Index Scan; PostgreSQL 15
prints `Index Scan using t_pkey` at `cost=0.28..8.30 rows=1`, `b < 0` its
`Filter`.

#### Fixed

- A comparison of a `bpchar` column with a constant now reads the
  column's ANALYZE statistics. The constant is keyed with its trailing
  blanks trimmed, as ANALYZE keys the column's values and `bpcharcmp`
  compares them, and a range places it between the histogram's bounds
  padded to the declared length, as `convert_string_datum` reads their
  datums. EXPLAIN's estimates and plans over a `char(n)` column now match
  PostgreSQL 15 for `=`, ranges and `IN` lists. A range or `IN` list on a
  text or `char(n)` key ANDed with a filter is still a Seq Scan where
  PostgreSQL uses a Bitmap Heap Scan (RP-1070, trimmed).
- EXPLAIN prints a `char(n)` column's `IN` / `NOT IN` list folded to one
  array constant, `(c = ANY ('{x1,"x2 "}'::bpchar[]))`, as PostgreSQL
  does, instead of `ARRAY['x1'::bpchar, 'x2 '::bpchar]`.

Fixes RP-1070 in part (tests/backlog/test_rp_found_rp693.py::test_explain_bpchar_key_with_a_filter; tests/test_rust_pg_bpchar_key.py::test_a_char_n_column_is_estimated_from_its_statistics).
Fixes RP-1311 (tests/backlog/test_rp_found_rp1070.py::test_explain_folds_a_bpchar_in_list).
