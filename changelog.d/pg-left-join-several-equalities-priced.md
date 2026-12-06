### EXPLAIN prices a LEFT join on two or more equalities

In the Rust PostgreSQL server, EXPLAIN of a two-table LEFT JOIN whose ON
holds more than one equality now shows the plan PostgreSQL picks. Before,
it drew the join as written, a Hash Left Join with every node at
`cost=0.00..0.00 rows=0 width=0`. Now it shows PostgreSQL's estimates and
picks which side to hash: the preserved side when that costs less (a Hash
Right Join), with or without ANALYZE, a further join filter, or an ORDER BY
over the join. Inner joins on several equalities and LEFT joins on one were
already priced; only this combination was left out.

#### Fixed

- `secantus-pg` (`scan_estimate.rs`, `hash_join_of_with`): a LEFT join's
  further hash clauses are priced as an inner join's are, their
  selectivities multiplied, and the join keeps at least the preserved
  side's rows (`calc_joinrel_size_estimate`).
  Fixes RP-1757 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join on two equalities over never analysed tables is priced])
  Fixes RP-1633 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a left join on two hash clauses is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's on equality written twice is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a left join on an expression pair and a column pair ordered by the column]); what is left, an ORDER BY of the nullable side's join key, stays open.

#### Known limitations

- A LIMIT over a join on two or more equalities, inner or LEFT, is still
  unpriced: filed as RP-2099.
