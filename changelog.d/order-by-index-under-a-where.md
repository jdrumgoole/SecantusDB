### Rust PG server: an ORDER BY an index gives, under a WHERE, reads the index

`explain select * from k where a < 50 order by a` on a table keyed on `a`
was drawn as an unpriced Sort over a Seq Scan filtered by `(a < 50)`.
PostgreSQL reads the primary key in its order through the WHERE's index
quals, with no Sort. The cost model already weighed that path. It was
drawn only when there was no WHERE, because nothing split the WHERE into
the index's `Index Cond` and the rest. The split that a plain index scan's
quals already get (`fix_indexqual_references`) now applies to this scan
too.

#### Fixed

- `explain select * from k where a < 50 order by a` prints PostgreSQL
  15.20's `Index Scan using k_pkey on k (cost=0.28..9.13 rows=49
  width=7)` with `Index Cond: (a < 50)` and no Sort.
- `... where a < 50 and b = 'v1' order by a` keeps `Filter: (b =
  'v1'::text)` beside the Index Cond. A descending key reads the index
  backwards. Under a LIMIT it is a `Limit (cost=0.28..1.18 rows=5)` over
  the scan. `select a ...` is an `Index Only Scan`. A two-column index
  takes the quals on both its columns as its Index Cond.
- `explain select a from k1000 where a < 20 order by a desc limit 3` is
  15.20's `Limit (cost=0.28..1.59 rows=3 width=4)` over an `Index Only
  Scan Backward`, not an unpriced Sort.
- EXPLAIN ANALYZE of these scans counts their rows and the rows their
  Filter removed.

Fixes RP-1066 (tests/backlog/test_rp_explain_costs.py::test_plan[an order by an index gives under a where is the index scan])
Fixes RP-1544 (tests/backlog/test_rp_explain_costs.py::test_plan[a descending limit over a range reads the index backward])

Filed RP-1844: EXPLAIN ANALYZE of an index scan under a Limit prints no counts.
