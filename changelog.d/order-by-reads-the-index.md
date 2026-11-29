### Rust PG server: an ORDER BY an index gives reads the index, as PostgreSQL does

With no WHERE, `select a from k order by a` on a table keyed on `a` was
drawn as an unpriced Sort over a Seq Scan. PostgreSQL reads the primary
key whole, in its order (`build_index_paths`' useful pathkeys), and keeps
that path wherever it is cheaper than the Sort. The server now weighs
each index whose order is the ORDER BY's against the Sort, under a LIMIT
or an OFFSET too. Where the index wins, it draws the index scan in the
Sort's place: forwards or backwards, index-only when the index holds
every column read, and with its `Heap Fetches` under ANALYZE. With a
WHERE the choice is still unpriced.

#### Fixed

- `explain select a+1 from k order by a` prints PostgreSQL 15.20's
  `Index Only Scan using k_pkey on k (cost=0.28..45.77 rows=1000
  width=8)` and no Sort. `select b from k order by a` is an `Index Scan`,
  and `... order by a desc` an `Index Only Scan Backward`.
- `... order by a desc limit 2 offset 1` is a `Limit (cost=0.32..0.41)`
  over the backward scan, and `... order by a offset 10` a `Limit
  (cost=0.71..43.27)` over the forward one.
- An OFFSET with no LIMIT over a Sort is priced, its Sort unbounded:
  `explain select * from e order by a offset 10` is `Limit
  (cost=64.85..67.33 rows=990)`.
- `enable_indexscan = off` disables the ordered index paths, so the Sort
  wins again.

Fixes RP-1066 in part (tests/backlog/test_rp_explain_costs.py::test_plan[an order by on a primary key a computed entry reads is an index scan])

Filed RP-1315: `enable_sort = off` does not disable a Sort.
