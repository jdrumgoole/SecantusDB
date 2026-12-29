### Rust PG server: EXPLAIN prints a bound parameter as its constant

An EXPLAIN sent through the extended protocol with bound values, as psycopg
sends `explain select b from t where c >= %s`, printed its scan with no
`Filter` line. PostgreSQL plans such a statement with each value in its
parameter's place, a constant of its type, and prints it:
`Filter: (c >= 'x19  '::bpchar)`, `(b = '5'::smallint)` for psycopg's small
integer. The Rust PostgreSQL server now does the same.

#### Fixed

- EXPLAIN with bound parameters prints each one as the constant it is
  bound to, typed as the client declared it. Fixes RP-1593
  (`tests/backlog/test_rp_found_rp1313.py::test_explain_prints_a_bound_parameters_filter`).
- An IN list whose members are cast to another integer type prints as one
  array constant, `b in ('3'::smallint, 4)` as `(b = ANY
  ('{3,4}'::integer[]))`
  (`tests/backlog/test_rp_found_rp1313.py::test_an_in_list_of_cast_integers_is_one_array`).
