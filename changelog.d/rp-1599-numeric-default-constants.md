### Rust PG server: a numeric column DEFAULT prints as PostgreSQL's constant, and a rule's NEW takes an integer default

`pg_get_expr(adbin, adrelid)`, `information_schema.columns.column_default`
and psql's `\d` now print a constant numeric DEFAULT as PostgreSQL 15.20's
ruleutils does, from the constant's own type: `'5000000000'::bigint`,
`'7'::smallint`, `'2.5'::double precision`, `(7)::bigint`, where this
server printed a bare number.

#### Fixed

- A DEFAULT that cooks to a number printed bare whatever its constant's
  type. It is now `get_const_expr` of that type: the literal's own for a
  number (`int4`, `int8` past it, `numeric` past that or with a point),
  the column's for a string read by its input function, with only an
  unsigned `int4` and a float-looking unsigned `numeric` left bare, and a
  number cast to another type printed as its coercion. Through CREATE
  TABLE, ADD COLUMN, `ALTER ... SET DEFAULT` and a domain's default.
- A rule's NEW read each integer, bigint, smallint and float column an
  INSERT left out as NULL instead of its DEFAULT; it now takes the default,
  of the column's type.
- Fixes RP-1599 (`tests/backlog/test_rp_explain_costs.py::test_plan[a bigint column default prints as its type]`,
  `test_plan[a smallint column default prints as its type]`; regression
  test `tests/test_rust_pgserver_slice.py::test_a_numeric_literal_default_prints_as_its_constant`).
- Fixes RP-2030 (`tests/backlog/test_rp_explain_costs.py::test_plan[a rule's new reads an integer column's default]`;
  regression test `tests/test_rust_pgserver_slice.py::test_a_rules_new_takes_each_left_out_columns_default`).
  Files RP-2031: an integer column's DEFAULT past `int4`'s range, kept as
  an expression default, still prints as a bare number.
