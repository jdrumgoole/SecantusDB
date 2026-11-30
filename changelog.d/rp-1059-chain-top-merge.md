### EXPLAIN draws a three-way chain whose top join is a merge join

The Rust PostgreSQL server's `EXPLAIN` now draws a chain of three tables
whose top join is a merge join, as PostgreSQL plans it. Before, it drew
the chain in its written order as hash joins, although the join order
search had picked the merge join. The joined pair below it is sorted, or
read as it is when its own merge join already leaves it in order. A
merged pair read as the inner input goes through a `Materialize`,
because a join cannot be rewound to a mark. Tables that were never
analysed are now drawn through their indexes too, and a filtered,
analysed table shows the scan the search priced.

Checking those plans against PostgreSQL also found three mistakes in the
search. One of them changed the order rows came back in, with no
`ORDER BY`. In randomised sweeps of 2,200 chains against PostgreSQL
15.20, plans matching rose from 1,391 to 1,878. No plan or row order that
matched before stopped matching.

#### Fixed

- `explain select x.c from p20 x join i3000 y on y.b = x.b join h3000 z
  on z.a = x.a` over analysed tables was drawn as written. It is now a
  Merge Join of `y`'s Index Only Scan and a Sort of the hash join of `z`
  and `x`. A Sort over the pair prints the first column of the pair's
  target list in the key's equivalence class, which need not be the one
  the Merge Cond reads. Fixes RP-1059, part
  (tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join merges its top join over a hashed pair],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join merges its top join over a merged pair in order],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join's sorted pair prints its target list's first key],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join merges never analysed tables through their indexes])
- A chain with a filtered, analysed table could print an index scan where
  the search had priced a sequential one. A chain with a merge join that
  reads a filtered table through its index was drawn as written
  (tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join draws the scan its search priced],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join merges a filtered side read through its index],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join merges an index-only side on its index cond]).
- Under a Merge Right Join that reads the joined pair in order, the search
  ran the pair as a hash join, so the rows could come back in an order
  PostgreSQL does not give them
  (tests/backlog/test_rp_explain_costs.py::test_a_merge_right_join_reads_a_chains_pair_in_order,
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join's merge right join reads its pair in order]).
- The search took a Merge Right Join's output to be in its key's order. As
  in PostgreSQL, it is in none. A pair's order is now kept only where the
  join above uses it
  (tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join drops a pair's order nothing above it reads]).
- A merge join that reads a join's output in order as its inner is now
  priced with the Materialize it needs, also in joins of four to eight
  tables
  (tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join materialises a merged pair it reads in order]).

#### Filed

- RP-1486: a merge join beside a removed join reads an index-only scan
  where PostgreSQL reads a plain index scan, because the removed join's
  column stays in the scan's target list.
