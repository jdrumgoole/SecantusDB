### A join chain fixed by a WHERE constant keeps its Nested Loops beside another equality in EXPLAIN

The Rust PostgreSQL server's EXPLAIN of `FROM e, k, k k2 WHERE e.a = k.a
AND k2.a = e.a AND e.a = 3 AND e.b = lower(k.b)` now prints the plan
PostgreSQL prints where each filtered scan returns one row: Nested Loops,
each inner table read through its index, and `Join Filter: (e.b =
lower(k.b))` on the lower join.

#### Fixed

- An `=` over two tables that is not a pair of columns is an equivalence
  class of its own, so beside it PostgreSQL chooses by cost between the
  Nested Loop and a join on the clause. Such a chain always printed Hash
  Joins over Seq Scans. Over scans of one row each the Nested Loops are the
  cheapest, in the order written, and now print. The clause is written as
  PostgreSQL generates it: a member over both sides of the join first, then
  the outer side's, and a constant last (`lower(k.b) = e.b` prints `(e.b =
  lower(k.b))`). A chain of ONs with the equality in its WHERE is the same.
- Such a chain's `Join Filter` lists its conjuncts by cost, the cheapest
  first, with a class's clause after the join's others at the same cost
  (`order_qual_clauses`). They were in the WHERE's order.
- A second pair of columns (`AND k2.b = e.b`), or an equality the class
  already implies (`AND k.a = k2.a`), made the chain Hash Joins.

Fixes RP-1316 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a three-way comma join's class constant beside an expression equality])
Fixes RP-1650 (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant chain's join filter is ordered by cost])
Fixes RP-1651 (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant chain beside another column equality])

#### Known limitations

- Where a filtered scan returns more than one row, a hash or merge join on
  the clause can be PostgreSQL's plan, and the chain still prints Hash
  Joins over Seq Scans. So does one whose further equalities share an
  operand or have a constant in their class, or whose ON holds one
  (RP-1316).
