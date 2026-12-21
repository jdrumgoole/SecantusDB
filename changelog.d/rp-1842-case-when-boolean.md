### A CASE/WHEN condition must be boolean

The Rust PostgreSQL server now refuses a searched CASE whose WHEN condition
is of a non-boolean type, as PostgreSQL's `coerce_to_boolean` does.

#### Fixed

- `select case when a then 1 end from pt` over an `int` column is 42804
  "argument of CASE/WHEN must be type boolean, not type integer" at the
  condition, where it returned a NULL per row.

Fixes RP-1842 (tests/backlog/test_rp_found_rp1293.py::test_a_case_when_condition_that_is_not_boolean_is_refused)
- A multi-row `INSERT ... VALUES` is no longer unified across rows with
  `select_common_type` (a regression from RP-1841): `insert into g values
  (1, 2), (true, default)` is again 42804 "column "a" is of type integer
  but expression is of type boolean", as `transformInsertStmt` coerces
  each row to the target columns (tests/backlog/test_rp_column_errors.py::test_insert_values_reference_forms).
