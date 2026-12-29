### A sort by a column the WHERE fixes is dropped over a FROM function and under a table's InitPlan, and a function's own column name resolves under an alias

`EXPLAIN` of a select over a function in FROM, such as `generate_series`,
`unnest` or `jsonb_array_elements_text`, drew a Sort by a column its WHERE
equates with a constant (`where g = 2 order by g`) or with a scalar
subquery's output (`where g = (select 2)`). PostgreSQL treats such a sort
key as redundant and reads the scan in no order, under a DISTINCT or a
`FETCH ... WITH TIES` too. The PostgreSQL server now plans these
selects the same way. A constant of another type family (`g = 2.5`) still
sorts, as PostgreSQL's does.

A table's column the WHERE equates with a scalar subquery's output
(`select a, b from e where a = (select 1) order by a, b`) was sorted by
too. PostgreSQL's subquery there is an InitPlan whose output fixes the
column, so the Sort is by `b` alone, or gone where every key is fixed,
with the column still counted in the scan's width; `EXPLAIN` now draws
and prices these plans as PostgreSQL does, a `SELECT DISTINCT` among them.

A function that names its own column, such as `jsonb_array_elements_text`
and its `value`, was refused with `column "value" does not exist` when the
statement had a WHERE and the FROM item an alias
(`select value from jsonb_array_elements_text('[1,2]') e where value = '1'`).
The column now keeps the function's name, as PostgreSQL keeps it, the
alias still reading the whole value.

#### Fixed

- Fixes RP-2139 (`tests/backlog/test_rp_found_rp303.py::test_a_function_column_equated_with_a_constant_sorts_nothing`,
  `tests/backlog/test_rp_function_constant_key.py`).
- Fixes RP-2094 (`tests/backlog/test_rp_target_initplans.py::test_an_order_by_a_column_equated_with_an_initplan_sorts_nothing`,
  `::test_rows_ordered_beside_a_column_equated_with_an_initplan`).
