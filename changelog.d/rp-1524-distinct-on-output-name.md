### A DISTINCT ON name finds an output column first

The Rust PostgreSQL server looks a bare name in `DISTINCT ON` up among the
select list's output names before the input columns, as PostgreSQL's
`findTargetlistEntrySQL92` does.

#### Fixed

- `select distinct on (y) x as y from t` answers instead of 42703, a join's
  `distinct on (i) i, d` finds the output `i`, and `distinct on (a) b as a,
  a as b` keys on the output `a`. A name two outputs carry with different
  expressions is 42702 `DISTINCT ON "q" is ambiguous`.

Fixes RP-1524 (tests/backlog/test_rp_function_join_order.py::test_distinct_on_names_an_output_column)
