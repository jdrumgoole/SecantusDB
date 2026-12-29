### The Rust PG server's EXPLAIN folds a cast constant as PostgreSQL does

PostgreSQL's planner runs a chain of casts over a constant, length and scale
modifiers included, and EXPLAIN prints the one constant it leaves. The Rust
PostgreSQL server now does the same where it printed the casts as written.

#### Fixed

- `c >= 'x19'::char(5)` prints `'x19  '::character(5)`, `c >= 'x19'::varchar(2)`
  over a `char(n)` column prints `'x1'::bpchar`, and `n >= 1.234::numeric(5,1)`
  prints `1.2::numeric(5,1)`, as on PostgreSQL 15.20. Fixes RP-1587
  (`tests/backlog/test_rp_found_rp1313.py::test_explain_folds_a_cast_constant`,
  `test_a_cast_constant_is_one_constant`).
- An IN list or array of constants cast to another string type folds to the
  column's array constant, `'{x19,x2}'::bpchar[]`.
- A view's definition prints a numeric constant under its length cast bare,
  `1.234::numeric(5,1)`
  (`test_a_view_prints_a_numeric_constant_bare_under_its_cast`).
