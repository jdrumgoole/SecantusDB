### Rust PG server: EXPLAIN ANALYZE draws and counts a class-constant join under a LIMIT, and a chain of three

When a join's WHERE fixes its key to a constant, PostgreSQL plans it as
a Nested Loop over two filtered scans. EXPLAIN ANALYZE now draws that
plan under a LIMIT too, and counts each node where the Limit stopped it.
`explain (analyze, costs off, timing off, summary off) select e.b, k.b
from e join k on e.a = k.a where e.a = 3 limit 1` prints `Limit` over
`Nested Loop (actual rows=1 loops=1)`. Under it, `Seq Scan on e` reports
`Rows Removed by Filter: 2`, because the scan stops at the row the Limit
takes. Before, this printed an uncounted `Hash Join`. A chain of three or
more such tables is drawn as Nested Loops and counted the same way.

#### Fixed

- The Limit lifted off a class-constant join with no ORDER BY now stays
  lifted under ANALYZE. The join's loop runs only until the Limit has
  its rows past its offset (`ExecLimit` asks for nothing after that), so
  each scan's rows and Filter rejections end at the row that completed
  them. A `LIMIT 0` prints every node below it `(never executed)`, and
  an OFFSET returns none of the rows the loop counted. Where an index
  scan stops part way, which of its rows it read is not known, so
  nothing is counted.
- A class-constant chain of three or more tables (RP-1065) is now drawn
  under ANALYZE, and each of its Nested Loops is counted. With no join
  clause, every outer row joins every inner one, and each inner scan runs
  once per row from its outer side.

Still open: the chain is drawn in its written order and with no
Materialize, where PostgreSQL may put a one-row index scan first and
materialise a rescanned inner side. ANALYZE counts the chain as it is
drawn (RP-1059 (5)). A class-constant join with an ORDER BY under a LIMIT
is still not drawn under ANALYZE.

Fixes RP-1571 (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a class constant join under a limit], tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a three-table class constant chain])
