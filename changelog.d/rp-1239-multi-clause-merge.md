### Rust PG server: EXPLAIN prices a merge join on several equalities, one an expression of each side

`EXPLAIN` of a two-table join on several ON equalities, one with an
expression on each side (`e.a + 1 = e2.a + 2 and e.b = e2.b`), printed an
unpriced Hash Join; with two such pairs it printed an unpriced Nested
Loop. It now prints PostgreSQL 15's priced Merge Join, each input sorted on
every clause's key in the ON's order (`Sort Key: ((e.a + 1)), e.b`) and
every clause in its `Merge Cond`. The cost model now weighs the merge path
of a join on several clauses against its hash paths, as
`sort_inner_and_outer` does: the merge clauses evaluated on each comparison,
and the scan fractions of its first clause. Where its clauses would read
their inputs in different fractions, the join stays unpriced unless the
hash path wins by more than the merge's sorts cost to start.

#### Fixed

- Fixes RP-1239 (tests/backlog/test_rp_explain_costs.py::test_plan[a join on an expression of each side beside a column pair is a merge join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on two expression pairs is a merge join])
- Filed RP-1367 (an ORDER BY a column of the merge's second clause), and
  added the same merge beside an ON inequality to RP-1240.
