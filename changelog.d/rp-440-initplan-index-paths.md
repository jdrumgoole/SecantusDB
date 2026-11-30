### Rust PG server: EXPLAIN reads a table through its indexes for an InitPlan's value

`EXPLAIN` of a query comparing a column with a scalar subquery
(`where a = (select 5)`) now chooses between a Seq Scan, an Index Scan, an
Index Only Scan and a Bitmap Heap Scan as PostgreSQL 15 does, and prices
the nodes above it over that scan.

#### Fixed

- `select * from k where a = (select 5)` over a primary key was a priced
  Seq Scan; it is `Index Scan using k_pkey`, with `Index Cond: (a = $0)`.
  The same choice is made under a Sort, a Limit, a hashed DISTINCT, a plain
  aggregate and a HashAggregate, and over a table never analysed.
- An ORDER BY an index already gives replaces the Sort with a scan of the
  index, backwards for DESC, its Index Cond and alias printed.
- Two bounds on one column, one or both an InitPlan's value, are estimated
  as a range (`a > $0 and a < 50` is 5 of 1000 rows, where it was 33), and
  `a = $0` prints after the other index conditions.
- A column PostgreSQL casts to compare (`a = (select 5.0::float8)`) is
  estimated without the column's statistics and priced for the cast, and
  is never an Index Cond.
- Grouped and plain aggregates over an InitPlan's scan that read a
  primary-key column (`sum(a)`) are priced.
- A Seq Scan whose total cost is within 1% of a cheaper index scan is kept
  when it starts cheaper (`add_path`'s fuzz), with or without an InitPlan:
  `select * from k where a > 667 and b = 'v3'`.
- Where a text index could win but its cost is not modelled, the plan is
  left unpriced rather than printed as a priced Seq Scan.

Trims RP-440 (tests/backlog/test_rp_explain_costs.py::test_plan[a grouped sum above an initplan's scan of an indexed table is priced], tests/backlog/test_rp_explain_costs.py::test_plan[an initplan's equality on an indexed column is an index scan], tests/backlog/test_rp_explain_costs.py::test_plan[an initplan's equality is a bitmap heap scan])
Fixes RP-1493 (tests/backlog/test_rp_explain_costs.py::test_plan[a seq scan within the fuzz of an index scan is kept])
Files RP-1494: a `min` or `max` of an indexed column.
