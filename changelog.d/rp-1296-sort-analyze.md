### Rust PostgreSQL server: EXPLAIN ANALYZE of a Sort prints its method and memory, and counts its scan

`explain (analyze) select * from e order by b` printed `Sort (actual
rows=1000 loops=1)` over a bare `Seq Scan on e`. A Sort over one table's
Seq Scan, on column keys, at the top of the plan or under its Limit, now
prints `Sort Method: quicksort  Memory: 71kB` (or `top-N heapsort` where a
LIMIT bounded it), the scan's `actual rows` and its Filter's `Rows Removed
by Filter`, and under a Limit the rows the Limit fetched from the Sort, as
PostgreSQL 15.20 does. The memory is `tuplesort.c`'s own accounting
transcribed: the scan's target list (the select list, then each ORDER BY
column it does not name), an aset.c context where a LIMIT may bound the
sort, and the bounded heap's build, which keeps the tuples it displaces
counted.

#### Fixed

- Fixes RP-1296 in part (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a sort prints its method and counts its scan], and the scenarios `analyze of a sort counts its scan's filter`, `analyze of a sort under a limit is a top-n heapsort`, `analyze of a sort its limit never bounds`, `analyze of a sort under with ties`). An ORDER BY expression, a sort past `work_mem`, and a Sort over a join or an aggregate stay open.
