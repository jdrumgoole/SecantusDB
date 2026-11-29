### Rust PG server: a LEFT JOIN whose WHERE fixes the outer key is PostgreSQL's Nested Loop Left Join over any inner key

`explain select e.b, n.b from e left join n on e.a = n.a where e.a = 3`
is now the priced `Nested Loop Left Join` PostgreSQL 15 plans when the
nullable side's key is not unique (`n_a` a plain index) or has no index
at all (`from k left join e on e.a = k.a where k.a = 3`): the outer key's
constant filters the nullable side too, the ON is the loop's `Join
Filter`, and over many outer rows the inner is a `Materialize`. Before,
only a nullable side whose constant fixed a unique key got that plan;
every other one was an unpriced `Hash Left Join` with every cost zero.

#### Fixed

- EXPLAIN of a two-table LEFT JOIN whose WHERE fixes the outer key, over
  a non-unique, unindexed or many-row nullable side.
  Fixes RP-1149 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key over a non-unique inner index], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key into an unindexed inner], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key over many inner rows], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key over many outer rows materializes a non-unique inner], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key over many outer rows materializes an unindexed inner])

#### Changed

- RP-1149 now holds what is left: the same join planned as joined rows
  (`select *`, a WHERE that also tests the nullable side or runs an
  expression comparison on the preserved side), and a nullable side read
  by a Bitmap Heap Scan.
