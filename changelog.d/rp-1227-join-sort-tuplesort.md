### An ORDER BY over a join spills and merges as PostgreSQL's tuplesort does

A select's ORDER BY over a join with no LIMIT kept its rows in runs of 16 MB
counted encoded, about fifteen times that once decoded. That meant every row
of a typical join was held in memory: 194,950 joined rows raised the
server's memory by 224 MB, where PostgreSQL sorts them on disk. That sort
is now PostgreSQL 15's external tuplesort:

- Each row is sized as the Sort's tuple (the select list, then the keys it
  does not name), and a run ends where `work_mem` as tuplesort counts it is
  spent.
- Each run keeps only that tuple's fields, is quicksorted, and is written
  to a tape. The tapes are taken in turn.
- The runs are merged by tuplesort's balanced merge and its heap.

So tied rows come out where PostgreSQL's merge puts them: twelve shapes at
`work_mem` from 64 kB to 64 MB match a PostgreSQL 15.20 cluster row for
row, where before only the three whose tied rows were indistinguishable
did. The 194,950-row sort now stays under 64 MB. A searched three-table
chain sorted the same way went from 246 MB to 38 MB.

#### Fixed

- Fixes part of RP-1227
  (tests/backlog/test_rp_join_memory.py::test_a_sorted_select_over_a_join_does_not_hold_its_rows,
  tests/backlog/test_rp_join_memory.py::test_a_sorted_select_over_a_searched_chain_does_not_hold_its_rows,
  tests/backlog/test_rp_sort_ties.py::test_a_spilled_join_sort_leaves_ties_where_postgres_does).

#### Found

- RP-2127: every other sort past `work_mem` (the single-table streamed sort,
  and the materialised sorts) still leaves tied rows where one in-memory
  quicksort does.
- RP-2128: a Nested Loop whose inner table an ON-clause restriction filters
  keeps the other table as its outer side, where PostgreSQL makes the
  filtered one outer.
