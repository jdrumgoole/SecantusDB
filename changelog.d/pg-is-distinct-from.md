### The PostgreSQL server plans IS DISTINCT FROM as PostgreSQL does, and compares two rows with a NULL field right

`a IS DISTINCT FROM 3` was an unpriced `(cost=0.00..0.00 rows=0)` scan.
`a IS NOT DISTINCT FROM 3` was planned as the equality `a = 3`: an Index
Scan over a key, where PostgreSQL reads a Seq Scan. A row comparison
`(a, b) IS [NOT] DISTINCT FROM (3, 'x')` printed `Filter: (...)`.

Each is now planned as in PostgreSQL 15:
- a DistinctExpr is the complement of its `=`'s selectivity, at one
  operator, and never an index qual;
- its NOT is the complement of that;
- two ROW constructors are `make_row_distinct_op`'s OR of their columns'
  DistinctExprs, under a NOT that is pushed down for IS NOT DISTINCT FROM.

#### Fixed

- **Wrong answer:** two ROW constructors with a NULL field were compared
  by the rows' `=`, which is NULL, so `(n, s) IS NOT DISTINCT FROM (NULL,
  's2')` matched no row and `IS DISTINCT FROM` every row. This was true in
  a WHERE, a select list, a CASE, a join's ON and a HAVING. They are now
  compared pair by pair, a NULL field being a value, as PostgreSQL does
  (`tests/test_rust_pgserver_slice.py::test_is_distinct_from_returns_postgresqls_rows`).
- Fixes RP-1960:
  - `(a is distinct from 3) or (b is distinct from 'x')` is priced
    `(cost=0.00..20.00 rows=1000)`;
  - `(a, b) is not distinct from (3, 'x')` prints `Filter: ((NOT (a IS
    DISTINCT FROM 3)) AND (NOT (b IS DISTINCT FROM 'x'::text)))` at
    `rows=1`
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by is distinct from]`,
  `[a scan filtered by rows not distinct]`). Seven more forms match
  PostgreSQL's plans.

#### Changed

- The lowering puts the DistinctExpr beside the comparison it is lowered to
  as a `$comment` (`DistinctExpr`, `DistinctExpr NOT`), and lowers `NOT (a IS
  [NOT] DISTINCT FROM 3)` as the other form instead of evaluating it row by
  row.
