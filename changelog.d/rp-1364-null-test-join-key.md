### Rust PG server: a join side's `IS NULL` test of its own key is priced

`EXPLAIN` of a join whose WHERE tests one side's join key `IS NULL` (`select
* from e join e e2 on e.a = e2.a where e.a is null`) now prints
PostgreSQL's costs and row counts instead of zeros: the test is a
restriction of that side's scan, as PostgreSQL's `NullTest` is, and no
constant of the key's equivalence class.

#### Fixed

- The cost model took `a IS NULL` on a join key for an equality fixing the
  key's class and refused to price the join. It is now a restriction that
  keeps the join clause, for an inner join, a LEFT join testing its
  preserved key (a `Hash Right Join`, as in PostgreSQL 15.20), and a LEFT
  join a strict conjunct makes inner.

Fixes RP-1364 (tests/backlog/test_rp_explain_costs.py::test_plan[an inner join whose where tests one side's key is null is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a left join whose where tests its preserved key is null is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a left join made inner beside a null test of its key is priced])
