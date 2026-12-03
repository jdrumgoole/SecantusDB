### Rust PG server: EXPLAIN ANALYZE of a Sort on an ORDER BY expression prints its method and memory

`explain (analyze) select * from w order by a % 7 limit 3` printed a bare
Sort with no counts below it. The Sort over one table's scan now computes
each ORDER BY expression into its tuple, as a column of the expression's
type after the select list's (`prepare_sort_from_pathkeys`), and prints
the rows, `Sort Method` and memory a PostgreSQL 15.20 cluster prints:
quicksort or top-N heapsort, with a stored key after an expression laid
out after it.

#### Fixed

- EXPLAIN ANALYZE of a Sort on an ORDER BY expression prints its
  `Sort Method`, its memory and its scan's counts.

Fixes RP-1296 in part (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a sort on an expression key])
