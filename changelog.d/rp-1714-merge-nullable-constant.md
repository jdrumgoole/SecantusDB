### Rust PostgreSQL server: EXPLAIN prices a LEFT join that merges its nullable side's index scan of its ON's constant

Take `sm left join kx on kx.a = sm.a and kx.a = 3 where sm.a < 2`. Here
PostgreSQL reads `kx` through its index on `a`, already in key order. It
sorts the one row left of `sm` and prints a `Merge Right Join (cost=1.54..6.36)`.
The merge stops reading the index early, past `sm`'s largest key. `EXPLAIN`
here had already priced that merge. But the plain nested loop and the hash
join came within the fuzz factor of each other, so the nested-loop branch
refused any join whose cheapest other path was a merge, and the join
printed unpriced.

The merge is now compared with the hash paths as PostgreSQL's `add_path`
compares them: after the merges and nested loops it kept, each hash path
either replaces one or is rejected, and `set_cheapest` takes the cheapest
total. So a merge within the fuzz factor of the hash join, with a lower
startup, is the plan too. One example is `k left join u on u.a = k.a and
u.a = 3 where k.a < 4`, a `Merge Left Join` of two filtered index scans.

#### Fixed

- `EXPLAIN` of a LEFT join that merges its nullable side, read through
  the index on its ON's constant, prints PostgreSQL's plan and costs. The
  rows a query returns do not change.
  Fixes RP-1714 (tests/backlog/test_rp_explain_costs.py::test_plan[a merge right join reads its nullable constant in order];
  also tests/backlog/test_rp_explain_costs.py::test_plan[a merge right join reads its nullable constant index-only],
  tests/backlog/test_rp_explain_costs.py::test_plan[a merge left join reads two filtered index scans]).
- An inner join of two subqueries, each bounding an indexed key, prints
  PostgreSQL's `Merge Join` of two Index Only Scans and its costs.
  Fixes RP-1856 (tests/backlog/test_rp_explain_costs.py::test_plan[an inner join of two subqueries bounded on an indexed key merges]).
- A join on an indexed key beside an expression comparison and a range
  over that key prints PostgreSQL's `Merge Join` and its costs. Fixes
  RP-1565 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a join of an index range beside an expression qual is priced]).

Still open, filed while working it: the same merge under an ORDER BY
(RP-2044), a WHERE constant that contradicts the ON's (RP-2045), and a
cent of rounding in a nested pair's hash join startup (RP-2046).
