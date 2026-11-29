### EXPLAIN of a FROM that mixes a JOIN and a comma item prints its WHERE

The Rust PostgreSQL server's EXPLAIN of `FROM e JOIN k ON e.a = k.a, k k2
WHERE k2.a = e.a` now prints PostgreSQL's `Hash Cond: (e.a = k2.a)` on the
top join. Before, the WHERE printed nowhere. With `AND e.a = 3` it now
prints the Nested Loops into each index that PostgreSQL prints. A comma join
of three tables now hashes on its WHERE equalities too, where it printed
them as Join Filters.

#### Fixed

- A FROM holding an explicit JOIN beside a comma item printed none of its
  WHERE: no join clause for the comma join, and no `Filter` or `Index
  Cond` on any scan. EXPLAIN now places that WHERE as it does an all-comma
  one. Each comma join's equality joins the equivalence class after the
  ONs' (`deconstruct_recurse` distributes a FROM list's own quals after
  its items'), and the join hashes on the class's first member on each
  side. A WHERE constant on the class now gives the class-constant Nested
  Loops (RP-1105), as it does for a chain of ONs or of commas alone.
- A three-table comma join (`FROM e, k, k k2 WHERE e.a = k.a AND k2.a =
  e.a`) printed each WHERE equality as the `Join Filter` of a Hash Join
  with no `Hash Cond`. It now prints the class's clauses as the Hash
  Conds, as PostgreSQL 15.20 does. A second equality within the same class
  (`k2.a = e.a AND k2.a = k.a`) adds no clause.

Fixes RP-1154 (tests/backlog/test_rp_explain_costs.py::test_plan[a join beside a comma item hashes on the where's equality], tests/backlog/test_rp_explain_costs.py::test_plan[a join beside a comma item takes the where's class constant])

Fixes RP-1321 (tests/backlog/test_rp_explain_costs.py::test_plan[a three-way comma join hashes on its where's class])

Files RP-1322: PostgreSQL's join search reorders a three-table FROM with a
comma item (a filtered comma table, one written first), which is still
drawn here in the order the FROM list gives.
