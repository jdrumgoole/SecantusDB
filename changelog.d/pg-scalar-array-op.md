### The PostgreSQL server plans `ANY` and `ALL` of any operator as one clause

`col < ANY (array)`, `col = ALL (array)` and every other `ANY` / `ALL`
but `= ANY` and `<> ALL` were planned as the separate comparisons they
are lowered to: `a < ANY (array[3, 5])` over a key was a BitmapOr of two
index scans, `a = ALL (...)` an index scan, and `a > ALL (...)` was
estimated from its larger bound alone. Each is now one ScalarArrayOpExpr,
as in PostgreSQL 15: it is priced by `scalararraysel` and costs half an
operator per element a row. It is an index qual only as `ANY` of a B-tree
operator, which a B-tree scans once per element.

#### Fixed

- `a < ANY (array[3, 5])` over an indexed column is one Index Scan with
  `Index Cond: (a < ANY ('{3,5}'::integer[]))`, at PostgreSQL's costs.
- `a = ALL (...)`, `a < ALL (...)` and the other `ALL` forms are no index
  qual: a Seq Scan with the `ALL` as its `Filter`.
- Fixes RP-1591: `b >= any(array[1900])` and `b between symmetric 19 and
  15` are priced (`cost=0.00..33.50 rows=101`, `0.00..51.00 rows=5`),
  where they were zero-cost, zero-row scans
  (`tests/backlog/test_rp_found_rp1313.py::test_a_symmetric_or_any_range_is_priced`).
- Their estimates are `scalararraysel`'s: `a > ALL ('{3,5}')` over 1,000
  rows is 992 rows, the product of its elements' selectivities.
- The answers are unchanged and match PostgreSQL's for every operator,
  type, NULL and empty array, in a join, an UPDATE and a DELETE
  (`tests/test_rust_pgserver_slice.py::test_any_and_all_of_every_operator_return_postgresqls_rows`).

#### Changed

- The lowering puts the node beside the comparisons it lowers to, as a
  `$comment` (`ScalarArrayOpExpr ANY < 2`), which every row passes and the
  planner reads.
