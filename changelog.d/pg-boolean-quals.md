### The PostgreSQL server plans a boolean column's quals as PostgreSQL does

A qual on a boolean column was priced as an equality: `where t` and
`where not t` cost one operator a row, `not t` was estimated as the share
of FALSE rows (NULLs left out), `t = false` printed as written, and
`t is true` was an unpriced `(cost=0.00..0.00 rows=0 width=0)` scan.
Each is now planned as in PostgreSQL 15:
- `simplify_boolean_equality` folds `t = true` / `t <> false` to `t` and
  `t = false` / `t <> true` to `NOT t`, and `negate_clause` pushes the
  NOT down (`(a > 5) = false` is `(a <= 5)`, `not (t is true)` is
  `t IS NOT TRUE`);
- the column alone is estimated by `boolvarsel`, its NOT as the
  complement, and `IS [NOT] TRUE | FALSE | UNKNOWN` by `booltestsel`;
- none of them costs an operator, so they sort first among the scan's quals.

#### Fixed

- Fixes RP-2016: `explain select b from d where t` is
  `(cost=0.00..15.00 rows=500 width=3)`, and `not t` over a column a
  quarter NULL is 750 rows, not 500
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a bare boolean column costs no operator]`,
  `[a not of a boolean column with nulls is the complement of the column]`).
- Fixes RP-2017: `t = false` prints `Filter: (NOT t)`, and `t is true` is
  priced `(cost=0.00..15.00 rows=500 width=3)`
  (`[a boolean column equal to false prints as its not]`,
  `[an is true over a boolean column is priced]`).
- Twelve more forms match PostgreSQL's plans in `test_rp_explain_costs.py`.
  The rows were right before and are pinned by
  `tests/test_rust_pgserver_slice.py::test_boolean_tests_and_equalities_return_postgresqls_rows`.

#### Changed

- A BooleanTest over a boolean column is lowered to its comparison, with
  the test beside it as a `$comment` (`BooleanTest IS_NOT_TRUE`), where it
  was evaluated row by row.
