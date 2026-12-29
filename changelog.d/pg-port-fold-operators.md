### Rust PG server: an operator over constants is folded before planning

PostgreSQL's planner runs an immutable operator whose operands are all
constants once, while planning, and plans with its result:
`where a < 1.5 * 2` filters by `(a)::numeric < 3.0`, `where b = 'v' ||
'1'` by `b = 'v1'::text`, and the estimate is the constant's. The Rust
PostgreSQL server folded only integer arithmetic; it now folds the
numeric, float, string and boolean operators too, and prices the
filters that come out of them as PostgreSQL 15.20 does.

#### Fixed

- An operator over constants is folded to its constant in EXPLAIN's
  filters and estimates. Fixes RP-1937
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a filter's numeric constant operand is folded]`,
  `tests/backlog/test_rp_explain_costs.py::test_plan[a filter's text constant operand is folded]`).
- An integer column in an IN list of numerics or floats is estimated
  as the cast expression PostgreSQL compares, not from the column's
  statistics.
- A cast with a type modifier (`(a)::numeric(10,2)`) is priced, with the
  type's length coercion call.
- An IN list of nine or more constants over an expression is priced as
  the hashed array comparison PostgreSQL builds.
