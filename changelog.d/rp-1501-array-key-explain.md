### Rust PG server: EXPLAIN prices an index on an array key

`explain select b from t where t = array[1, 1] and b < 0` over an
analysed table with a B-tree index on an `int[]` column printed an
unpriced Seq Scan. PostgreSQL 15 prints a Bitmap Heap Scan with its
`Recheck Cond`, `Filter` and costs.

#### Fixed

- ANALYZE's correlation of an array column now prices its index scans,
  as an integer's or a byte-ordered string's does. EXPLAIN's plan, costs
  and conditions for an `=` or a range against an `ARRAY[...]` of
  constants (or an array literal) over an indexed array now match
  PostgreSQL 15. The constant prints folded (`'{1,1}'::integer[]`),
  with the comparison as the scan's `Index Cond` / `Recheck Cond`, not
  its `Filter`.
- A constant array on the left, `ARRAY[1, 1] = t`, is planned as the
  column's clause through the commutator, as `t = ARRAY[1, 1]` is. The
  `Recheck Cond` prints it as written and the `Index Cond` with the key
  on the left.
- An unindexed array's `= ARRAY[...]` prints after the scan's other
  conditions, where PostgreSQL places an equivalence class's clause.
  EXPLAIN had printed it first, as written.

Fixes RP-1501 (tests/backlog/test_rp_found_rp1070.py::test_explain_array_key_with_a_filter).
Fixes RP-1813 (tests/backlog/test_rp_found_rp1070.py::test_explain_array_constant_on_the_left).
Fixes RP-1814 (tests/backlog/test_rp_found_rp1070.py::test_explain_orders_an_array_equality_after_a_filter).
