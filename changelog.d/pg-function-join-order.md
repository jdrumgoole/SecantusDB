### Rust PG server: a join of functions or VALUES lists returns rows in PostgreSQL's order

With no ORDER BY, `select i, d from generate_series(1, 3) i,
generate_series(1, 2) d` returned its rows in the order the items were
written. PostgreSQL sizes each item, searches for the cheapest way to nest
them, and returns the rows in that plan's order; `INSERT ... SELECT`,
`array_agg` and a LIMIT all see it. The search is now PostgreSQL's
(`standard_join_search` over relations no clause joins), with its costs for
a function scan, a VALUES scan, a nested loop and a Material. It is not
"smaller side first": of two VALUES lists the longer is outermost.

Joins with a WHERE, a LATERAL item, a subquery or a stored table still run
in the order written, and are filed.

#### Fixed

- `secantus-pgplan` (`func_join`, `joincost::cross_join_order`): built-in
  set-returning functions and VALUES lists joined by `,`, `CROSS JOIN` or
  `JOIN ... ON true` are ordered by the join search. A function's rows are
  its support function's (`generate_series` of integers, `unnest` of an
  array) or its `prorows`; a bound parameter is read, a subquery's or an
  outer row's value is not, as in PostgreSQL's planner. Fixes RP-1521
  (tests/backlog/test_rp_function_join_order.py::test_a_join_of_two_functions_puts_the_smaller_outermost).
- `secantus-pgplan`: a join of two items, one a subquery with column
  aliases, reads the aliased columns. `select v.x from (select 1 as x, 2 as
  y) v(y, x), t` answered NULL for PostgreSQL's 2, and a name only the
  aliases gave was 42703. Fixes RP-1523
  (tests/backlog/test_rp_function_join_order.py::test_a_two_table_join_reads_a_sides_column_aliases).
