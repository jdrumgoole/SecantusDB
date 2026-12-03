### Rust PG server: EXPLAIN prices a WHERE that compares rows

A scan filtered by a row comparison, such as `where (a, b) = (3, 'x')` or
`where (a, b) in ((3, 'x'))`, drew the right Filter but printed every cost
as zero. Parse analysis turns a row comparison into its columns'
comparisons, as PostgreSQL's `make_row_comparison_op` and
`transformAExprIn` do, so the planner now prices it as it prices the same
comparisons written out by hand. Each plan was compared with PostgreSQL
15.20's.

#### Fixed

- `(a, b) = (3, 'x')` is the AND of `a = 3` and `b = 'x'`, and `(a, b) <>
  (3, 'x')` the OR of their inequalities. Each is priced like those
  comparisons written out, including a key's Index Scan with an Index Cond.
  A join on `(e.a, e.b) = (k.a, k.b)` is now a Hash Join on both keys.
- A row's IN list is one such comparison for each member, ORed together,
  and a NOT IN list is ANDed. A one-member list is that member's
  comparison.
- A comparison of one-column rows (`row(a) < row(3)`) is the plain
  operator expression.

Fixes RP-1415 (tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by a row comparison], tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by a row in list of one])
