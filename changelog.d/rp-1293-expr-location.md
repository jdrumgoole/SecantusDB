### An error at an operator expression is placed where the expression starts

The Rust PostgreSQL server placed an error raised at an operator
expression at its operator; PostgreSQL places it at the expression's
leftmost token.

#### Fixed

- `select distinct a from (values (1)) v(a) order by a+0` is 42P10 at
  position 51, the `a`, as on PostgreSQL 15, where it was 52, the `+`.
  The location an error takes from an expression now follows PostgreSQL's
  `exprLocation`: an operator expression, a function call (`x at time zone
  y`), `AND` / `OR`, `IS NULL`, `IS TRUE`, `x IN (subquery)` and a named
  argument are placed at the leftmost of their own location and their
  leading operand's; a `COLLATE` and an indirection (`(r).f`, `a[1]`) at
  their argument.
- Fixes RP-1293 (`tests/backlog/test_rp_found_rp1126.py::test_an_unlisted_order_by_expression_is_refused_at_its_start`).
- Files RP-1839 (an INSERT or UPDATE of a boolean expression into an
  `int` column is accepted and written as 0 / 1), RP-1840 (LIMIT / OFFSET
  argument checks), RP-1841 (`select_common_type` for VALUES and ARRAY),
  RP-1842 (a CASE/WHEN condition that is not boolean) and RP-1843
  (`integer = text` is not an undefined operator), each with a gap test in
  `tests/backlog/test_rp_found_rp1293.py`.
