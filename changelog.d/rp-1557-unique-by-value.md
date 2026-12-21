### Rust PG server: UNIQUE and EXCLUDE see equal intervals and wide numerics

A UNIQUE, PRIMARY KEY or all-`=` EXCLUDE now compares an `interval` by its
span and a `numeric` by its value, as PostgreSQL's `interval_eq` and
`numeric_eq` do, so `'24:00'` beside `'1 day'`, or `1e41` beside the same
value at `numeric(60,2)`, is refused instead of stored twice.

#### Fixed

- An `interval` UNIQUE / PRIMARY KEY refuses `'24:00'` beside `'1 day'`
  (23505), and an all-`=` EXCLUDE refuses it 23P01 with PostgreSQL's
  "conflicts with existing key" DETAIL (it answered 23505); the same
  holds for the `jsonb` and nondeterministic-collation EXCLUDEs checked by
  the same path.
- A `numeric` UNIQUE that can hold values too wide for Decimal128 looks a
  wide value up by value through its index, on INSERT, UPDATE and COPY
  and within one batch; an all-`=` EXCLUDE compares wide numerics by
  value (23P01).

Fixes RP-1557 (tests/backlog/test_rp_found_rp1340.py::test_a_unique_sees_equal_intervals, tests/backlog/test_rp_found_rp1340.py::test_a_unique_sees_equal_wide_numerics)
