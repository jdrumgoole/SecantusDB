### Rust PG server: a nested loop beside an `OR` filter of an indexed column is priced

A nested loop whose side carries an index equality and an `OR` reading
the index's column, with an arm no index serves, now prints
PostgreSQL's costs: `explain select e.b from e join k on e.a < k.a where
k.a = 5 and (k.a = 7 or k.b = 'v5')` is `Nested Loop (cost=0.28..35.80
rows=333 width=3)` over an Index Scan with `Filter: ((a = 7) OR (b =
'v5'::text))`, where it printed zero costs.

#### Fixed

- An `OR` beside a side's index quals is refused only where it could be
  a BitmapOr, every arm reading an indexed column. PostgreSQL's
  `generate_bitmap_or_paths` gives up on an `OR` with an arm that has
  no index path, so that `OR` is only a filter of the rows the scan
  fetches, which the side's estimate already prices.

Fixes RP-1445 (tests/backlog/test_rp_explain_costs.py::test_plan[a nested loop over an index equality beside an or of its column is priced])
