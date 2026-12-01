### Rust PG server: EXPLAIN VERBOSE draws the plan EXPLAIN draws, with every join's output

`EXPLAIN VERBOSE` of three joined tables printed the joins in the order
they were written, where `EXPLAIN` of the same query printed the order the
planner picks: two different plans for one query. VERBOSE now prints the
planner's, and lists each node's `Output` for hash and merge joins in any
order, RIGHT and FULL joins included, in chains and between two tables. A
join that a `WHERE` or another join's `ON` turns into an inner or a LEFT
one prints as that join. Before, most of these printed no `Output` at all.

#### Fixed

- `EXPLAIN VERBOSE` of a three-table chain drew another plan than `EXPLAIN`.
  Fixes RP-1059 in part (tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a chain in the order the search picks], tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a chain over a merge right join])
- `EXPLAIN VERBOSE` of a RIGHT JOIN, of a FULL JOIN below an inner join,
  and of an outer join a `WHERE` reduces printed the plain plan.
  Fixes RP-966 in part (tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a right join atop an inner pair], tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a full join a where reduces in a chain], tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a full join an inner join above reduces], tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a right join of two tables])
