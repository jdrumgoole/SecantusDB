### Rust PG server: a `char(n)` range is estimated from its constant as written

`explain select b from t where c >= 'x19  '` over an analysed `char(5)`
column estimated 981 rows, the estimate for `'x19'`; PostgreSQL 15
estimates 982. The rows returned were right.

#### Fixed

- EXPLAIN now places a `char(n)` range bound in its histogram bin by the
  constant's own value, trailing blanks and a `char(n)` cast's padding
  included, as `convert_string_datum` reads it; the comparison still
  ignores them. It holds for a literal, a cast or a bound parameter, on
  either side of the operator, in a BETWEEN, under NOT or OR, in a join,
  a UNION arm, an UPDATE or a DELETE. Two bounds in one statement on the
  same table, column and operator that differ only in their blanks are
  still estimated from the trimmed constant (RP-1589).

Fixes RP-1313 (tests/backlog/test_rp_found_rp1070.py::test_range_estimate_reads_the_constant_as_written, tests/backlog/test_rp_found_rp1313.py::test_a_range_reads_its_constant_as_written, tests/backlog/test_rp_found_rp1313.py::test_a_bound_parameter_is_read_as_written).
