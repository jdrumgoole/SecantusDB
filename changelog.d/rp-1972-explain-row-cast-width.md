### EXPLAIN refuses a ROW cast of the wrong width

The Rust PostgreSQL server now checks a `ROW(...)::composite` cast's width
while it analyses the statement, as PostgreSQL's `coerce_record_to_complex`
does, so `EXPLAIN` refuses it with 42846 instead of printing a plan.

#### Fixed

- `explain select ... where (row(s.a, s.b)::box2).w > 0` against a one-field
  `box2` is 42846 `cannot cast type record to box2`, as the statement is,
  before any planning.
  Fixes RP-1972 (tests/backlog/test_rp_nonnullable.py::test_explain_refuses_a_row_cast_of_the_wrong_width)
