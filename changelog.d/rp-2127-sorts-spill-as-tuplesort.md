### The PostgreSQL server's sorts past `work_mem` leave tied rows where PostgreSQL's do

A sort larger than `work_mem` used to put tied rows wherever a single
in-memory quicksort happened to leave them. That covered a single table's
ORDER BY, a join sorted through a cursor, and a join sorted on an
expression. `secantusd-pg` now runs these sorts as PostgreSQL 15's
tuplesort does: it writes runs to tape where `work_mem` runs out and
merges them. Each row is counted at the size of the tuple PostgreSQL's
Sort keeps: the select list, plus any sort keys it does not name. Rows
whose sort keys are equal therefore come back in PostgreSQL's order,
whether the query is sent as a plain query, an extended one or through a
cursor.

Measured against a private PostgreSQL 15.20 cluster. Each query was sent
as a plain query, an extended query and through a cursor (the cursor
probe compares with PostgreSQL's own cursor plan):

| shape | `work_mem` | cases | identical |
| --- | --- | --- | --- |
| one table's ORDER BY (60,000 rows; select lists, NULLs, expression keys, a computed filter) | 64kB, 256kB, 1MB, 4MB | 108 | 108 |
| a join's ORDER BY on expressions and columns (up to 146,799 rows) | 64kB, 1MB, 4MB, 64MB | 120 | 99 |
| a join's ORDER BY through a cursor | 1MB, 4MB, 64MB | 12 | 10 |

The 21 join cases that still differ are two known items:

- 12 are an equi-join whose own row order is not PostgreSQL's (RP-2027,
  with or without an ORDER BY).
- 9 are the computed select-list column RP-2127 still covers.

The two cursor cases left are the same computed column. RP-2127's two
gap tests, filed with that item, were open on `main` before this change.

#### Fixed

- **One table's ORDER BY past `work_mem`.** It is tuplesort's external
  sort, on both paths:
  - a streamed scan uses `external_sort::RunBuilder::with_sort_tuple`;
  - rows kept materialised, such as rows a computed WHERE filters, use
    `external_sort::tuplesorted`.

  The rows are counted by their Sort tuple (`join_analyze::SortTuple`,
  shared with EXPLAIN ANALYZE). A datum sort counts no tuple memory.
- **The sort reads its input in heap order.** Where the free space map
  placed a table's rows out of insertion order, the rows now reach the
  sort in ctid order, as PostgreSQL's Seq Scan reads them
  (`external_sort::in_heap_order`). This changes which tied rows come
  first even when the sort fits in memory.
- **A join's ORDER BY on an expression is streamed.** Each key is
  computed per joined row, and the computed column is sized in the Sort
  tuple (`heap::minimal_tuple_len_projected`).
- **A materialised join's ORDER BY past `work_mem` spills as
  tuplesort's does.** This covers a cursor over a join.

Fixes RP-2127 in part: a single table's sorts, streamed and materialised;
a join's, materialised and on expressions; and through a cursor. The
regression tests are:

- `tests/backlog/test_rp_sort_ties.py::test_a_spilled_table_sort_leaves_ties_where_postgres_does`;
- `tests/backlog/test_rp_sort_ties.py::test_a_spilled_expression_sort_leaves_ties_where_postgres_does`;
- `tests/backlog/test_rp_sort_ties.py::test_a_cursor_over_a_spilled_join_sort_leaves_ties_where_postgres_does`.

RP-2127 stays open for a select-list column computed under the Sort
(`select e.a + 0, … order by e.a + 0`), which is still sorted in memory
(`test_a_spilled_sort_of_a_computed_column_leaves_ties_where_postgres_does`).
