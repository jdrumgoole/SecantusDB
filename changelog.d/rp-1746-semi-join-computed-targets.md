### Rust PG server: EXPLAIN draws the join of an IN / EXISTS beside a computed select list

`secantusd-pg`'s EXPLAIN of an `IN` or `EXISTS` over a table unique on the
compared column draws the inner join PostgreSQL's `reduce_unique_semijoins`
plans, whatever the select list computes from the outer table.

#### Fixed

- `explain select a, 1 from e where a in (select a from k)` (`k.a` the
  primary key) printed `Seq Scan on e` with `Filter: (...)`, and so did any
  select list holding a constant or an expression (`e.a * 2`, `upper(b)`,
  `count(*)`); PostgreSQL 15 prints the `Hash Join` on `(e.a = k.a)`. The
  join was written only for a select list of the outer table's bare
  columns. Each column an expression reads is now taken from the outer
  table, and a reference the statement cannot resolve stays refused
  (`42P01`).
- A select list's InitPlan (`select a, (select 1) from e ...`) was dropped
  when EXPLAIN drew that inner join, or the plan without a removed LEFT
  JOIN (`select e.a, (select 1) from e left join u on u.a = e.a`), in the
  statement's place. Both now carry it.
- Fixes RP-1746 (`tests/backlog/test_rp_target_initplans.py::test_a_semi_join_beside_a_constant_target`).
- Fixes RP-2070 (`tests/backlog/test_rp_target_initplans.py::test_an_initplan_survives_a_removed_join`).
