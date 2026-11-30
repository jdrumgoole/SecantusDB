### Rust PostgreSQL server: every aggregate but `sum(money)` has a state, and searched joins stream

An earlier change moved the common aggregates onto PostgreSQL's transition
states. The rest now follow: `variance` / `stddev`, the `regr_*` family,
`bit_and` / `bit_or` / `bit_xor`, `range_intersect_agg`, interval `sum` /
`avg` and `CREATE AGGREGATE` aggregates all advance a state a row at a time.
An aggregate with DISTINCT or an ORDER BY of its own sorts its arguments
alone, on disk past 32 MB, and advances its state over them in order, as
`nodeAgg.c` does; `percentile_cont`, `mode` and the other ordered-set
aggregates read such a sort directly. Over a join of 194,950 rows,
`stddev` used to raise the server's memory 284 MB and now raises it 4, and
`count(distinct ...)` went from 107 MB to 31.

A join of three to eight tables whose order PostgreSQL's search picks was
read whole before its first row went out. Its last join now streams, to a
select with no LIMIT or ORDER BY and to an aggregate: 208,980 rows of a
four-table join took 498 MB and now take 31.

Doing this the way PostgreSQL does turned up six wrong answers, all fixed. A DISTINCT
aggregate other than `array_agg` and `string_agg` read its values in the
order they arrived, so `json_agg(distinct x)` came out unsorted and a
`sum(distinct ...)` of floats could round differently; jsonb values were
sorted as text. The variance of a `numeric` NaN or infinity was NULL or 0
where PostgreSQL answers NaN. A float variance or regression that
overflows answered a number where PostgreSQL raises an error. And a
streamed join kept the written order of a join below its top, where that
join's own plan puts its rows in another. `array_agg` of a stored timestamp
dropped its microseconds. Worst, adding, subtracting or negating intervals
never checked their range: a debug server closed the connection, and a
release build does not check integer overflow, so it would return a
different interval. Both are now PostgreSQL's 22008 error.

#### Changed

- A GROUP BY with a DISTINCT, ordered or ordered-set aggregate counts the
  memory its rows take, not their encoded size, against its bound. Past it
  the rows are sorted by the group key and one group's states are held at
  a time.
- A sort written to disk merges its runs 64 at a time as it writes them, so
  the files it holds open no longer grow with its rows.

#### Fixed

- A DISTINCT aggregate reads its values sorted, and jsonb ones in jsonb
  order.
- `variance`, `var_pop`, `stddev` and `stddev_pop` of a `numeric` NaN or
  infinity are NaN.
- A float `variance` / `stddev`, or a regression aggregate other than
  `regr_count`, that overflows is an error (22003).
- Interval `+`, `-` and negation, and interval `sum` and `avg` (windowed
  too), are an error (22008) past an interval's range.
- `array_agg` keeps a stored timestamp's microseconds.
- A streamed join runs the joins on its left by their own plans, so its
  rows come out in the order PostgreSQL's plan gives them.

Fixes RP-1227 in part (tests/backlog/test_rp_join_memory.py::test_an_aggregate_without_a_state_over_a_join_does_not_hold_its_rows, tests/backlog/test_rp_join_memory.py::test_a_distinct_aggregate_over_a_join_does_not_hold_its_rows, tests/backlog/test_rp_join_memory.py::test_an_ordered_set_aggregate_over_a_join_does_not_hold_its_rows, tests/backlog/test_rp_join_memory.py::test_a_select_over_a_searched_join_does_not_hold_its_rows, tests/backlog/test_rp_join_memory.py::test_a_select_over_four_searched_tables_does_not_hold_its_rows).
Fixes RP-1507 (tests/backlog/test_rp_aggregate_states.py::test_a_distinct_aggregate_reads_its_values_sorted).
Fixes RP-1508 (tests/backlog/test_rp_aggregate_states.py::test_the_variance_of_a_numeric_nan_or_infinity_is_nan).
Fixes RP-1509 (tests/backlog/test_rp_aggregate_states.py::test_a_float_variance_that_overflows_is_an_error).
Fixes RP-1510 (tests/backlog/test_rp_aggregate_states.py::test_a_streamed_join_runs_the_joins_below_it_by_their_plans).
Fixes RP-1511 (tests/backlog/test_rp_aggregate_states.py::test_interval_arithmetic_past_its_range_is_an_error).
Fixes RP-1512 (tests/backlog/test_rp_aggregate_states.py::test_array_agg_of_a_stored_timestamp_keeps_its_microseconds).
