### Rust PG server: a WHERE comparing `ARRAY[column]` is typed by the table

`select x from t where array[x] = array[1]` over an `int` column was
refused with 42883 `operator does not exist: text[] = integer[]`, and so
were `@>` / `<@` and the same WHERE in an UPDATE or a DELETE. The check for
mismatched array operands typed `ARRAY[x]` without the table, so the column
read as `text`; it now takes the column's type, as PostgreSQL does.

#### Fixed

- Fixes RP-1801 (tests/backlog/test_rp_found_rp1312.py::test_a_where_of_an_array_of_one_column)
