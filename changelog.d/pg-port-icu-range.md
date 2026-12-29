### A range over a column under an ICU collation is estimated

Over `t text collate "en-x-icu"`, indexed and analysed, `select b from a where
t < 'b'` was an unpriced Seq Scan: the comparison runs on the collation's sort
keys, which no storage filter serves, so EXPLAIN had nothing to estimate.
PostgreSQL compares the constant with the column's statistics under the
collation and plans a Bitmap Heap Scan over the index, `cost=4.32..12.38
rows=5` on 15.20, as now here.

#### Fixed

- EXPLAIN estimates an ordering comparison of a column with a constant under
  the column's deterministic ICU collation: the most common values, the
  histogram and the index's ends are compared under the collation, and the
  constant is placed in its bin by the database's `C` collate. The statement
  still compares under the collation when it runs. Fixes RP-1806
  (`tests/backlog/test_rp_found_rp1070.py::test_explain_prices_a_range_under_an_icu_collation`,
  `tests/backlog/test_rp_icu_range.py`).
