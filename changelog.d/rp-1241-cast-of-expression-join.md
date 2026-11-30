### Rust PG server: EXPLAIN prices a join on a cast of an expression

`EXPLAIN` of a two-table join whose ON casts an expression (`(e.a +
1)::bigint = e2.a`) printed an unpriced Nested Loop with the equality as its
Join Filter: a cast was priced only over a bare column. It now prints
PostgreSQL 15's plan and costs, a Hash Join or a Merge Join. The cast is
charged from its operand's type, along with the coercions the operand's
operators add (`(e.a * 1.5 + e.a)::int` makes `e.a` numeric twice). A cast of
an expression in a join filter is priced the same way.

#### Fixed

- Fixes RP-1241 (tests/backlog/test_rp_explain_costs.py::test_plan[a join on a cast of an expression is a hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a left join on a cast of an expression is a hash left join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on a cast of an expression to text is a merge join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on a cast of an expression of each side is a merge join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on a cast within a cast's operand is a hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on a cast of an expression its operator coerces is a hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on a cast of an expression beside an inequality is a merge join], tests/backlog/test_rp_explain_costs.py::test_plan[a join filter over a cast of an expression is priced])
- A join filter whose operators coerce a column (`e.a + 1.5 < e2.a`) was not
  charged for the coercions. Fixes RP-1386 (tests/backlog/test_rp_explain_costs.py::test_plan[a join inequality its operators coerce is charged the coercions], tests/backlog/test_rp_explain_costs.py::test_plan[a join not-equal its operands' operators coerce is charged the coercions])
- A join key was charged for an operator over constants (`e.a + 2 * 3`),
  which PostgreSQL folds. Part of RP-1391
  (tests/backlog/test_rp_explain_costs.py::test_join_key_is_not_charged_for_a_folded_operator);
  the condition still prints it unfolded.
- Filed RP-1387 (a join on a cast that adds no work), RP-1388 (a cast key
  beside a column pair), RP-1389 (a merge anti join on an expression),
  RP-1390 (a condition that concatenates an integer with a literal), RP-1391
  (a constant operand printed unfolded), RP-1392 (an index probe by a
  coerced key) and RP-1393 (a join on a call, a COALESCE or a CASE).
