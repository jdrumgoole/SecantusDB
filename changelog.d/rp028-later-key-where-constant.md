### A sort key the WHERE clause fixes no longer changes which tied rows a join returns

Take a join with `WHERE t1.b = 2 ORDER BY t0.c DESC, t1.b LIMIT 5`. Every row has the same `t1.b`, so PostgreSQL leaves it out of the sort: the column is in an equivalence class with a constant, and its pathkey is redundant. It then plans the join as if the ORDER BY were `t0.c DESC` alone. The Rust PostgreSQL server's join order search declined such a query, and the join that ran in its place left rows tied on `t0.c` in another order. Under a LIMIT, that can change which rows come back.

The search now leaves such a key out as well. The planner decides from the operator in the query, as PostgreSQL does, not from the filter it becomes. `t1.b IN (2)` and `NOT (t1.b <> 2)` are the equality. `t1.b IS NOT DISTINCT FROM 2` and `t1.b = ANY ('{2}')` keep the same rows, but PostgreSQL makes no equivalence class of them, so it still sorts by the column. A condition in an outer join's ON does not fix the key either, because the join adds rows where the column is NULL.

#### Fixed

- Rust PG server: under a LIMIT, a join's ORDER BY key after the first that the WHERE equates to an integer constant, and that no join clause reads, is a redundant pathkey. Across six join-order matrix variants of 810 shapes, 316 more shapes match PostgreSQL 15.20 and none fewer. Not covered yet: a constant on a column a join clause reads, and a constant on the ORDER BY's first key (RP-028, part).

Fixes RP-028, part (tests/backlog/test_rust_postgres_gaps.py::test_a_four_table_star_desc_then_a_key_the_where_fixes, tests/backlog/test_rust_postgres_gaps.py::test_the_operator_says_whether_a_where_fixes_a_later_key)
