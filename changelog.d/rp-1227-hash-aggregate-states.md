### Rust PostgreSQL server: aggregates hold their states, not their rows

PostgreSQL never holds an aggregate's input. Each group keeps a small
transition state per aggregate, each row advances it, and a HashAggregate
whose groups outgrow its memory spills the rows of new groups to disk and
groups them in a later pass. `secantusd-pg` now works the same way for
`count`, `min` / `max`, `bool_and` / `bool_or` and a numeric `sum` / `avg`,
with any argument, with a FILTER, and grouped or not.

The difference shows most over a join, whose rows can far outnumber its
tables'. Grouping 194,950 joined rows into ten groups used to raise the
server's memory about 200 MB, as did summing an expression over a join, or
aggregating a subquery that is a join. Each now stays within tens of
megabytes, most within five. Aggregates without a state (`stddev` and the
other statistical ones), DISTINCT aggregates, and a plain select over a join
whose order is searched still hold their rows.

Two wrong answers found on the way are fixed as well. An aggregate over a
subquery that is a plain two-table join ignored the outer query's WHERE, so
`select count(*) from (select ... join ...) s where ...` counted every joined
row. And an aggregate's argument was evaluated even for rows its FILTER
drops, so `sum(10 / a) filter (where a <> 0)` failed with a division by zero
where PostgreSQL answers; the same held for window aggregates.

#### Changed

- A GROUP BY whose aggregates all have a transition state is hashed
  whatever its size, and spills by the group key's hash past its memory
  bound. Without an ORDER BY, the groups of a large one no longer come out
  in key order (PostgreSQL leaves that order unspecified).

#### Fixed

- An aggregate over a join, or over plain subqueries of one, holds no
  joined row where every aggregate has a transition state.
- The outer WHERE of an aggregate over a two-table joined subquery is
  applied.
- A FILTER is tested before the aggregate's arguments, in plain, grouped,
  grouping-set and window aggregates.

Fixes RP-1227 in part (tests/backlog/test_rp_join_memory.py::test_a_sum_of_an_expression_over_a_join_does_not_hold_its_rows, tests/backlog/test_rp_join_memory.py::test_a_grouped_aggregate_over_a_join_does_not_hold_its_rows, tests/backlog/test_rp_join_memory.py::test_an_aggregate_over_a_subquery_of_a_join_does_not_hold_its_rows, tests/backlog/test_rp_join_memory.py::test_an_aggregate_over_a_two_table_subquery_does_not_hold_its_rows, tests/backlog/test_rp_join_memory.py::test_a_filtered_aggregate_over_a_join_does_not_hold_its_rows).
Fixes RP-1484 (tests/backlog/test_rp_aggregate_input.py::test_an_outer_where_over_a_joined_subquery_is_applied).
Fixes RP-1485 (tests/backlog/test_rp_aggregate_input.py::test_a_filter_is_tested_before_the_arguments).
