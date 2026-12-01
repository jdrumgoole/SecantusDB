### Rust PG server: an equality a join repeats is one join clause

`EXPLAIN` of `e join k on e.a = k.a and e.a = k.a` hashed on the equality
twice and estimated one row for it, where PostgreSQL 15.20 makes the two
one equivalence class, hashes on it once and estimates 1000. A repeat in an
inner join's ON, either way round, is now dropped before the join is
planned, so the query is planned as the one without it: its costs, its
order under a third table, and its `EXPLAIN ANALYZE` counts.

What PostgreSQL keeps is kept: an outer join's ON makes no equivalence
class, and neither does an `=` that is not mergejoinable (`xid`, `box` and
their kin).

#### Fixed

- Fixes RP-1314 (tests/backlog/test_rp_explain_costs.py::test_plan[a join's on equality written twice]), with the regression scenarios beside it.
- An equality of an inner join's ON that the WHERE or a later ON repeats is one clause too, where it was a Join Filter over an unpriced join; so is one a WHERE proves a LEFT join's. Fixes RP-1417 (tests/backlog/test_rp_explain_costs.py::test_plan[a where repeating the on's equality]).
- An equality over an expression written twice (`e.a = f.a + 1 and e.a = f.a + 1`) filtered `f` by `(a + 1) = (a + 1)` and estimated five rows of it. Fixes RP-1630 (tests/backlog/test_rp_explain_costs.py::test_plan[a join's expression equality written twice]).
- Files RP-1631 (a join on a type whose `=` is not mergejoinable), RP-1632 (`x = x` as `IS NOT NULL`), RP-1633 (a LEFT join on two hash clauses), RP-1634 (an UPDATE's FROM join order), RP-1635 (an EXISTS over a join), RP-1636 (the HINT for a name a sibling item hides), RP-1637 (an ON's outer reference a later item shadows) and RP-1638 (a repeat with and without its table's name).
