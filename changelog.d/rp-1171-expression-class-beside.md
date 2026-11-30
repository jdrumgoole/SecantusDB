### Rust PG server: an expression join's equivalence class is priced beside a WHERE, a join filter or an aggregate, and as a nested loop

Since RP-1117 a join whose expression key shares a class with another
clause (`e.a = k.a - 1 and e.a = k.a`) has made PostgreSQL's equivalence
class: one join clause, and the side holding two members filtered by
their equality. That was priced only for an inner ON join with nothing
else beside it. It is now priced, and printed as PostgreSQL 15 prints it,
beside a WHERE that compares the tables' other columns with constants,
beside an ON inequality (the join's `Join Filter`), and under a plain
aggregate. Where both sides are restricted to a few rows, the nested loop
over a Materialize that PostgreSQL keeps is now the plan: an inner join's
nested loops are added before its hash paths (`add_paths_to_joinrel`),
and a hash path replaces one only when it is cheaper beyond the fuzz
factor. The rows returned do not change.

#### Fixed

- `explain select e.b from e join k on e.a = k.a - 1 and e.a = k.a where
  k.b = 'v1'` prints `Hash Join (cost=22.51..40.15 rows=1 width=3)`, with
  `k` filtered by `((b = 'v1'::text) AND ((a - 1) = a))` in one `Filter`.
- `... and e.b < k.b` keeps `Hash Cond: (e.a = k.a)` and the inequality
  its `Join Filter`, wherever the ON wrote it (a join filter is no longer
  counted among the class's members).
- `explain select count(*) from e join k on e.a = k.a - 1 and e.a = k.a`
  prints the class's join clause and restriction under the Aggregate.
- `e join k on e.a = k.a + 1 and e.a - 1 = k.a and e.a = k.a` is
  `Nested Loop (cost=0.00..40.39 rows=1 width=3)` over a `Materialize`.
- A join side's width counts a column its join filter reads beside a
  WHERE (`e join k on e.a = k.a and k.b > e.b where k.b > 'v1'` hashes
  `k` at `width=7`, not 4).

Fixes RP-1171 (tests/backlog/test_rp_explain_costs.py::test_plan[an expression class beside a where restricts its side by both], tests/backlog/test_rp_explain_costs.py::test_plan[an expression class beside an on inequality keeps it the join filter], tests/backlog/test_rp_explain_costs.py::test_plan[an aggregate over an expression class prices its join], tests/backlog/test_rp_explain_costs.py::test_plan[an expression class restricting both sides nests loops])
Fixes RP-1346 (tests/backlog/test_rp_explain_costs.py::test_plan[a join filter's column beside a where is carried by its scan])
