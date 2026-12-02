### Rust PG server: EXPLAIN folds an `ARRAY[...]` of constants into one array constant

`explain select b from t where c = any(array['x1','x2']::bpchar[])`
printed `Filter: (c = ANY (ARRAY['x1'::bpchar, 'x2'::bpchar]))`, the
array as it was written. PostgreSQL 15's planner evaluates an array built
of constants once (`eval_const_expressions`), and EXPLAIN prints the
constant it leaves: `Filter: (c = ANY ('{x1,x2}'::bpchar[]))`.

#### Fixed

- An `ARRAY[...]` of literals in an EXPLAIN condition, bare or cast to an
  array type, prints as the one array constant PostgreSQL folds it to, in
  `array_out`'s form: `'{1,2}'::integer[]`, `'{x1,"x2 "}'::bpchar[]`,
  `'{}'::bpchar[]`, a NULL member as `NULL`. Members are integers,
  numerics (exponents applied, scale as written: `'{15,7.50}'`),
  double-precision numbers and strings; a cast to `char(n)` /
  `varchar(n)` truncates each member to its length, and `char(n)` pads
  it (`'{"x1   ",abcde}'::character(5)[]`). An array holding a column is
  printed as built, as before.
- An array compared with `= ANY` / `<> ALL` against a column of another
  type is coerced whole to that type, which PostgreSQL folds with the
  constants (`n = any(array[1, 2])` over a numeric is `'{1,2}'::numeric[]`,
  a `varchar[]` or `bpchar[]` constant against a text column is a
  `text[]`, its blanks trimmed from a `bpchar`) and otherwise shows as a
  cast: `(ARRAY[1, b])::numeric[]`, `(ia)::numeric[]`. EXPLAIN had printed
  `Filter: (...)` there, or left the plan's `Filter` line out entirely.

Fixes RP-1312 (tests/backlog/test_rp_found_rp1070.py::test_explain_folds_an_array_cast_to_bpchar)

#### Found

- RP-1801: a WHERE that is one comparison of an `ARRAY[...]` holding a
  single column (`where array[x] = array[1]`) is refused with 42883, the
  array typed `text[]`. Filed with its gap test,
  tests/backlog/test_rp_found_rp1312.py::test_a_where_of_an_array_of_one_column.
