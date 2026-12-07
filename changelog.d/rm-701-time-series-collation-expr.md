### A time-series read under a collation, or with an `$and` in `$expr`, streams as mongod's does

The Rust MongoDB server read a time-series collection whole at the command
when a string filter ran under a collation, or when an `$expr` was more than
one comparison with a constant. mongod 8.2 reads the buckets in order
through its cursor stage for both: under a collation a string comparison
derives no bucket bound (the buckets' `control.min` / `control.max` compare
without it), a numeric meta filter beside it still uses the meta index, and
an `$expr` `$and` derives the bucket bounds of each of its clauses.

#### Fixed

- A time-series aggregate with a string filter under a collation buffers
  what mongod's does (1,023, 255 and 1,151 measurements after a delete, where
  it read 1,999, 399 and 2,879).
- An `$expr` that is an `$and` of comparisons, or compares a computed
  operand, no longer reads the collection whole.

Fixes RM-701 (tests/backlog/test_rm_701_time_series_remainder.py::test_a_time_series_string_filter_under_a_collation_buffers_as_mongod, tests/backlog/test_rm_701_time_series_remainder.py::test_a_time_series_expr_that_is_no_single_comparison_buffers_as_mongod)
