### The join order search plans a three-table chain over analysed tables

`secantusd-pg` now runs its join order search over a chain of three tables
that ANALYZE has measured, pricing each table from its statistics, where
before it drew such a chain in the order the query wrote it. A FULL JOIN
that an inner join above reduces, a RIGHT JOIN atop an inner pair, and a
chain whose WHERE filters one table are drawn and run in the order
PostgreSQL 15 picks.

#### Fixed

- `explain select ... from e full join k on e.a = k.a join e e2 on e2.a =
  k.a` over analysed tables printed a `Hash Left Join` hashing `e`. It now
  prints PostgreSQL's `Hash Right Join` hashing `k`, under the join to
  `e e2`. A RIGHT JOIN atop a chain now hashes its preserved table, and a
  table the WHERE filters is joined first, as PostgreSQL does.
- The search prices an analysed table where its model is PostgreSQL's
  exactly: the scans' rows and costs come from the statistics, a key's
  distinct count from `get_variable_numdistinct`, and its index is
  correlated as ANALYZE measured. That holds when every join key has no
  MCV list and no NULLs, and every merge reads both inputs whole
  (`mergejoinscansel`). Any other chain is still drawn as written. A
  sweep of 3,456 chains over analysed tables against PostgreSQL 15.20 went
  from 563 to 796 plans matching. None stopped matching, and every row
  came back in the same order as before.
- Fixes RP-1064 (`tests/backlog/test_rp_explain_costs.py::test_plan[a full join an inner join reduces hashes its unique side]`).
  Fixes RP-1063 (`tests/backlog/test_rp_explain_costs.py::test_plan[a right join atop a chain hashes its preserved relation]`).
  Fixes RP-1059 in part (`tests/backlog/test_rp_explain_costs.py::test_plan[a filtered relation of a three-way join is joined first]`).
  RP-1059 stays open for merges over part of an input, keys with common
  values, and parameterized nested loops, each with a new gap test.
