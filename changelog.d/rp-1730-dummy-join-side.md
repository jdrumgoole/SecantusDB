### Rust PG server: EXPLAIN prints a join side that a constant FALSE WHERE empties as a dummy relation

`secantusd-pg`'s EXPLAIN of an outer join to a subquery whose WHERE folds
to constant FALSE or NULL (`e left join (select * from k where false) s on
s.a = e.a`) now prints PostgreSQL 15's plan: the side is pulled up and made
a dummy relation, a `Result` with `One-Time Filter: false` under the Hash,
and the join's clauses read its columns unqualified (`Hash Cond: (e.a =
a)`), since no plan node scans it. An inner join whose ON, or a pulled-up
side's WHERE, folds to FALSE is a dummy join, one `Result`, as in
PostgreSQL. The rows were already right.

#### Fixed

- A LEFT, RIGHT or FULL join to a subquery of one table whose WHERE folds
  to FALSE or NULL printed a `Subquery Scan` over the table's scan, or the
  table's index scan, with no `One-Time Filter`. A CTE read once and a
  view with such a body pull up the same way.
- An inner join whose ON has a conjunct that folds to FALSE or NULL
  printed a Hash Join with `Join Filter: false`; PostgreSQL prints
  `Result  (cost=0.00..0.00 rows=0 width=...)`, `One-Time Filter: false`.
- Fixes RP-1730 (`tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a subquery of no rows]`,
  `test_plan[a full join to a subquery of no rows]`).
- Fixes RP-2047 (`tests/backlog/test_rp_explain_costs.py::test_plan[an inner join to a subquery of no rows]`,
  `test_plan[an inner join whose on is constant false]`).
- Files RP-2048: a join to a dummy relation is unpriced (every node prints
  zeros), and RP-2049: a left join over the dummy side's column is not
  reassociated into the dummy side, as PostgreSQL does.
