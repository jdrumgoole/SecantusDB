### Rust PG server: EXPLAIN prices an index on a text key

`explain select b from t where t = 'x1' and b < 0` over an analysed table
with a non-unique index on a `text` column printed a Seq Scan, and the
same scan without the filter an unpriced Index Scan (`cost=0.00..0.00`);
PostgreSQL 15 prints a Bitmap Heap Scan with its `Recheck Cond`, `Filter`
and costs.

#### Fixed

- ANALYZE's correlation of a `text`, `varchar` or `char(n)` column now
  prices its index scans wherever the column's collation compares by
  bytes (`C`, `POSIX`, `C.UTF-8`, its own or the database's). EXPLAIN's
  plans and costs for an `=`, a range, an `IN` list, an ORDER BY and an
  ORDER BY with LIMIT over such a key now match PostgreSQL 15. An
  expression index still differs (RP-1070, trimmed).
- An index scan's cost over a unique index reads the index's pages from
  the B-tree model, as a non-unique one's already did. It had assumed
  keys inserted in order, so a primary key loaded out of order was
  mispriced.
- EXPLAIN declines to price a join of two collations where a side's key
  is indexed, and a join inequality on a string key, rather than read an
  index under a collation that is not its own.

Fixes RP-1070 in part (tests/backlog/test_rp_found_rp693.py::test_explain_non_unique_text_index_with_a_filter, tests/backlog/test_rp_found_rp1070.py::test_a_join_never_probes_an_index_of_another_collation).
Fixes RP-1498 (tests/backlog/test_rp_found_rp1070.py::test_a_unique_index_is_priced_at_its_real_size).
