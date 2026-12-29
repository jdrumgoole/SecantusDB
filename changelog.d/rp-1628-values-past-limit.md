### A VALUES row past a LIMIT is no longer evaluated

The Rust PostgreSQL server resolves a `VALUES` list at planning, so a row
that a `LIMIT` above never fetches had its domain CHECK run anyway:
`select y from (values (1::dpos), ((-1)::dpos)) v(y) limit 1` failed
with 23514 where PostgreSQL 15.20, whose Values Scan projects a row only
when it is fetched, answers `1`. A plain projection of a VALUES subquery
under a constant LIMIT now cuts the rows at the first one past the limit
whose domain coercion fails. Every other constant is still evaluated, as
PostgreSQL folds it at planning (`(1/0)` past the limit is still 22012).

#### Fixed

- Fixes RP-1628 (tests/backlog/test_rp_found_rp1353.py::test_values_rows_past_a_limit_are_not_evaluated)
- Regression: tests/backlog/test_rp_found_rp1353.py::test_values_rows_a_limit_fetches_are_evaluated
