### Rust PostgreSQL server: EXPLAIN reads an outer join's nullable side through an index on its ON's constant

In `e left join u on u.a = e.a and u.a = 3`, PostgreSQL puts `u.a = 3` in
an equivalence class below the outer join (`ec_below_outer_join`). That
class never makes the join clause redundant (`EC_MUST_BE_REDUNDANT`), so
`u.a = e.a` is still hashed, merged or probed on, and the constant
restricts the scan of `u`. `EXPLAIN` here treated it as an inner join's
constant, which leaves no join clause, and printed the join unpriced, over
a `Seq Scan` where PostgreSQL reads an index.

Such a LEFT or RIGHT join of two tables on one equality is now priced, its
nullable side read by the cheapest scan: an index, index-only or bitmap
heap scan, or a sequential one. A view's or a subquery's WHERE pulled up
into the ON is read the same way. A merge join over that scan is still
unpriced (RP-1714).

#### Fixed

- `EXPLAIN` of a LEFT join whose ON sets its nullable key to a constant
  prints PostgreSQL's plan and costs. The rows a query returns do not
  change.
  Fixes RP-1327 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's constant on its nullable side is an index condition]).
- Where such a side's B-tree is not unique, the nested loop probing it by
  the outer row is weighed too, and printed with both index conditions
  (`Index Cond: ((a = o.a) AND (a = 3))`;
  tests/backlog/test_rp_explain_costs.py::test_plan[a left join probes its nullable index beside its constant]).
- An anti join whose nullable side is read through an index on its join
  key for its own ON condition is priced where its other paths are
  (tests/backlog/test_rp_explain_costs.py::test_plan[an anti join's constant on its nullable side is an index condition]).
- A LEFT join of two tables whose ON sets its nullable key to two
  different constants is priced, the gated `Result` under its Hash. Fixes
  RP-1596 in part
  (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's contradictory on gates its priced nullable side]).
