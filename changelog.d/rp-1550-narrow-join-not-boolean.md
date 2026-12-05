### Rust PG server: a two-table join with `NOT` of a boolean column is planned as PostgreSQL plans it

A join of two tables on one equality whose WHERE held `NOT` of a boolean
column (`where k.a = 3 and not d.t`) went unpriced. EXPLAIN printed a
`Hash Join` at zero cost where PostgreSQL prints a `Nested Loop` over
`Filter: ((NOT t) AND (a = 3))` and the primary key's Index Scan. The
same WHERE with `d.t` was already right. Each side's scan now prices
`NOT col` as the filter a one-table WHERE lowers it to, the column's
FALSE rows. Over tables never analysed the same pricing picks the plan
whose order such a join returns its rows in, which now matches
PostgreSQL's (measured on a hash join of 300 and 200 rows). The rows
themselves were already correct.

#### Fixed

- EXPLAIN of a two-table join beside `NOT` of a boolean column.
  Fixes RP-1550 (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join beside a NOT of a boolean column])

#### Added

- Filed, found while working RP-1550: RP-2016 (a qual on a boolean column
  is priced as an equality: one operator a row, and `NOT col` its FALSE
  rows, NULLs left out) and RP-2017 (`col = false` is not folded to `NOT
  col`, and `IS TRUE` over a boolean column is unpriced).
