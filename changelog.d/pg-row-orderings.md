### The PostgreSQL server plans an ordering of rows as PostgreSQL does

`(a, b) < (3, 'x')` was an unpriced `(cost=0.00..0.00 rows=0)` scan. Its NOT
printed as the opposite ordering, and every row was checked by a
residual evaluated row by row.

It is now lowered to its exact three-valued form: the OR, over the
columns, of the equalities before a column and that column's strict
comparison. The RowCompareExpr sits beside that form as a `$comment`.

It is planned as in PostgreSQL 15:
- **Selectivity:** its first pair's operator alone (`rowcomparesel`), never
  paired with another clause on the column.
- **Cost:** one operator a column, so a cheaper qual is checked first.
- **NOT:** it stays `NOT (ROW(a, b) < ROW(3, 'x'::text))`.
- **Tables never analysed:** the executor's estimates read it at
  DEFAULT_INEQ_SEL.

#### Fixed

- Fixes RP-1959: `explain select * from e where (a, b) < (3, 'x')` is
  `Seq Scan on e (cost=0.00..20.00 rows=2 width=7)`
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by an ordering of rows]`).
  Seven more forms match PostgreSQL's plans, and
  `tests/test_rust_pgserver_slice.py::test_orderings_of_rows_return_postgresqls_rows`
  pins the answers.
