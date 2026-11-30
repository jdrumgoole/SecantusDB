### EXPLAIN ANALYZE counts below a Merge Join

On the Rust PostgreSQL server, `EXPLAIN ANALYZE` of a Merge Join over two
Sorts now prints what PostgreSQL 15 counts below it, where before it
printed only the join's own rows. Each Sort shows the rows the merge
actually read from it, which is not the table's size: the merge stops
reading a side once the other runs out, and reads a group of inner rows
again for every outer row that matches it. Each Sort also shows
`Sort Method: quicksort  Memory: NkB`, and each scan its rows and the
rows its Filter removed. The memory figure follows `tuplesort.c`'s own
accounting: the SortTuple array, which doubles as it fills, plus each
tuple's chunk in the sort's memory context. A sort that would spill past
`work_mem` is still left unannotated.

#### Fixed

- `EXPLAIN ANALYZE` of a Merge Join on one key, each side a Sort over a
  Seq Scan, printed no counts on its Sorts and scans. Inner and LEFT merge
  joins, the two this server plans today, now match a private PostgreSQL
  15.20 cluster in the text, JSON, YAML and XML formats, NULL keys and
  re-read groups included. The replay of `ExecMergeJoin` transcribes the
  RIGHT, FULL, semi and anti paths too, and a replayed count that does
  not equal the rows the join returned leaves the plan unannotated.
  Fixes RP-1033 (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a merge join on an expression key])

#### Found

- RP-1296: a plain Sort's ANALYZE (`select * from e order by b`) still
  prints no `Sort Method` and no counts on its scan
  (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a sort prints its method and counts its scan]).
- RP-1297: a FULL JOIN on an expression key is planned as a Nested Loop
  Full Join, where PostgreSQL plans a Merge or Hash Full Join
  (tests/backlog/test_rp_explain_costs.py::test_plan[a full join on an expression key is a merge join]).
