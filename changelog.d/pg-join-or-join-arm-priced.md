### Rust PostgreSQL server: EXPLAIN prices a join beside an OR with an arm joining the two tables

`explain select * from e join e e2 on e.b = e2.b and (e.a < e2.a or e.b =
'v1')` printed its Hash Join with every cost zero; it is now PostgreSQL
15.20's `Hash Join (cost=27.50..1670.00 rows=40000 width=14)`, and on an
expression key the Merge Join PostgreSQL picks rather than an unpriced
Nested Loop.

#### Fixed

- An OR beside a join's equality, in its ON, its WHERE or a comma join's
  WHERE, one of whose arms is a `<`, `<=`, `>`, `>=` or `<>` between the
  two tables, was left unpriced. Each arm is now estimated as
  `clause_selectivity` does it: an arm that joins the two tables as the
  join filter it would be alone (`DEFAULT_INEQ_SEL`, `neqjoinsel`), an arm
  over one table from that table's statistics, combined by
  `clauselist_selectivity_or`. Inner and LEFT joins, Hash and Merge Joins.
- Fixes RP-1374 (`tests/backlog/test_rp_explain_costs.py::test_plan[a join on an equality beside an on or is priced]`,
  with eleven more scenarios beside it, and
  `secantus-pgplan` `joins::tests::an_or_arm_joining_two_tables_is_a_join_clause`).
