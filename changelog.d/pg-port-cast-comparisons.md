### Rust PG server: EXPLAIN prices a comparison over a cast column, a decimal literal and other types

EXPLAIN of a single-table SELECT now prices, as PostgreSQL 15.20 does, a
WHERE that compares an integer column with a decimal literal (`a = 5.0`,
which PostgreSQL compares as `(a)::numeric = 5.0`), arithmetic with one
(`(a * 1.5) > 3`), and a comparison of a type other than a number or a
string with a constant (`c::tsquery = 'a'`, `c::inet = '1.2.3.4'`).
These printed `cost=0.00..0.00 rows=0 width=0` before.

#### Fixed

- A column compared with a constant of a type PostgreSQL casts the column
  to (an integer with a numeric or float8, a numeric with a float8) is a
  comparison of an expression in the planner port: no statistics
  (`eqsel`'s default, two bounds paired as a range), the cast and the
  operator charged per row, no index on the column taking it, and an
  ORDER BY of the column keeping its Sort. Fixes RP-1769
  (tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by a comparison over a cast column]).
- The expression analysis reads a decimal literal as `make_const` types
  it (`numeric`, or `int8` for an integer too wide for `int4`), folds a
  number cast to a float or numeric into that type's constant, and
  compares two sides of one other type when the operator's restriction
  estimator (`oprrest`, now in the operator table) is the one the
  planner models: `eqsel`, `neqsel` and `scalarltsel` with its kin.
  Fixes RP-423
  (tests/backlog/test_rp_explain_costs.py::test_plan[estimate of numeric arithmetic compared with a constant]).
