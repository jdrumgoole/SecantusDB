### Rust PG server: EXPLAIN prints a CASE on one line, and prices it

PostgreSQL's EXPLAIN deparses an expression with no pretty-printing, so
a CASE in a filter, a sort key or an output list is printed on one
line: `Filter: (CASE WHEN (a > 0) THEN a ELSE 0 END = 5)`. The Rust
PostgreSQL server laid it out across lines, as `pg_get_viewdef` does.
It now prints it as PostgreSQL 15.20 does, and estimates the plans
around it the same way.

#### Fixed

- EXPLAIN prints a CASE on one line. Fixes RP-1946
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a case in a filter is printed on one line]`).
- A CASE filter is priced, on one table and on one side of a join.
- An expression over both sides of a join compared with a constant
  (`e.a + k.a = 10`) is priced as the join filter PostgreSQL makes of
  it.
- A LEFT join's WHERE comparison over its nullable side that keeps the
  NULL-extended rows (`COALESCE(k.b, 'x') = 'v1'`) is priced as the
  join's Filter. Part of RP-1981
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a left join filtered above by a coalesce of its nullable side is priced]`).
