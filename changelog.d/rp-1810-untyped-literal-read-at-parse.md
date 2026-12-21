### Rust PG server: an untyped literal is read by its type's input function before any row is

PostgreSQL's parse analysis reads each untyped string literal it types
(`coerce_type`) before the plan runs, so a bad literal is an error even
where no row reaches it. The Rust PostgreSQL server read it only as a row
was evaluated.

#### Fixed

- `select 'x'::int from (values (1)) s(k) where false`, `k + 'x'`,
  `'$ ?? x'::jsonpath` and `'{}'::jsonb @? '$ ?? x'` under the same WHERE
  are 22P02 / 42601 at the literal, as on PostgreSQL 15.20, not zero rows.
- An unknown beside a column of a VALUES list or subquery in FROM takes
  that column's type: `prepare p as select k + $1 from (values (1)) s(k)`
  lists `{integer}` in `pg_prepared_statements`, where it said `{text}`
  (`tests/test_rust_pgserver_slice.py::test_unknown_beside_a_values_column_takes_its_type`).
- A parameter beside a column takes the column's type only where an
  operator takes it: `prepare p as select a like $1 from t` over an
  integer `a` no longer types `$1` as an integer, and `col = any($1)`
  no longer types the array parameter as the column's element type.

The read covers built-in types whose input needs no catalog or session
setting (integers, numeric, floats, boolean, json, jsonb, jsonpath, uuid),
for a cast's literal or an operator's operand, and runs once the statement
has succeeded, so an error the statement raises still comes first.

Fixes RP-1810 (tests/backlog/test_rp_jsonpath_input_errors.py::test_untyped_literal_is_read_while_parsing)
