### A sort past `work_mem` over a computed select-list column leaves tied rows where PostgreSQL's does

A computed column in the select list, such as `select e.a + 0, e.b … order
by e.a + 0`, used to keep its sort in memory past `work_mem`. That put
tied rows where a single quicksort leaves them. `secantusd-pg` now sizes
that sort's tuple as PostgreSQL does, so it spills and merges as
PostgreSQL's tuplesort does. The tuple is the select list in order, with
each computed column (computed below the Sort, `make_sort_input_target`)
as a column of its expression's type, plus each sort key that names no
column of it. A key written exactly as a select-list expression is that
column, as PostgreSQL's parser makes it (`findTargetlistEntrySQL99`), not
a second copy.

Against a private PostgreSQL 15.20 cluster, 13 such queries were run over
a join and a single table, at 64kB, 1MB, 4MB and 64MB of `work_mem`, each
as a plain query, an extended query and through a cursor. All 156 cases
are identical.

#### Fixed

- **A sort past `work_mem` over a computed select-list column** spills
  and merges as PostgreSQL's does.
  - The planner records the output column each ORDER BY key is written as
    (`Select::order_targets`).
  - `join_analyze::SortTuple` lays out the select list's computed columns,
    which the materialised path computes below the Sort
    (`sort_input_key`).
  - A select-list column postponed above the Sort (a volatile one, or an
    expensive one under a LIMIT or in a cursor) is not sized yet. Its sort
    stays in memory.

Fixes RP-2127
(`tests/backlog/test_rp_sort_ties.py::test_a_spilled_sort_of_a_computed_column_leaves_ties_where_postgres_does`).
