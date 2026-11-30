### Rust PostgreSQL server: an aggregate over a join no longer holds every joined row

`select count(*) from e join f on e.a > f.a` over 2,000 x 100 rows raised
the server's memory 227 MB for 194,950 joined rows, where PostgreSQL holds
only the 100 inner rows. The join streamed, but the ungrouped aggregate over
it folded its input a 16 MB chunk at a time by the rows' encoded size,
about a fifteenth of what each held decoded, so no chunk ever filled. The
chunk is now counted by what its rows hold in memory, and the same count,
`min`, `max` or column `sum` holds a chunk's worth of rows however large the
join (3,979,900 rows: no rise).

#### Fixed

- An ungrouped `count` / `min` / `max` / `bool_and` / `bool_or` / column
  `sum` or `avg` over a join, or over a large table, holds at most 16 MB of
  decoded rows at a time.

Fixes RP-1227 in part (tests/backlog/test_rp_join_memory.py::test_an_inequality_join_does_not_hold_its_rows, tests/backlog/test_rp_join_memory.py::test_an_aggregate_over_an_equality_join_does_not_hold_its_rows); a sum of an expression, a GROUP BY and a join under a FROM-subquery still hold their rows.
