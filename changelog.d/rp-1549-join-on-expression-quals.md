### Rust PG server: EXPLAIN prices a join whose ON filters one table by an expression

`EXPLAIN` of a join whose ON holds a conjunct over one table that is no
plain column comparison -- `length(e.b) > 1`, a regular-expression match
-- left the join unpriced: a Hash Join of zero costs, and a LEFT JOIN whose
WHERE fixes its outer key stayed that Hash Left Join where PostgreSQL
draws a Nested Loop Left Join. The cost model now reads such a conjunct
where PostgreSQL runs it: an inner join's in its table's scan, as a
WHERE conjunct, and an outer join's ON conjunct over its nullable side in
that side's scan. Each is priced there, and a LEFT JOIN whose WHERE keeps
only its NULL-extended rows becomes the anti join PostgreSQL makes of it
where such a conjunct is strict in the column it tests.

#### Fixed

- `explain select e2.b, e.b from e2 left join e on e.a = e2.a and
  length(e.b) > 1 where e2.a = 3` prints PostgreSQL 15's `Nested Loop
  Left Join (cost=0.00..40.01 rows=1 width=6)` with `Join Filter: (e.a =
  e2.a)` over `e`'s `Filter: ((a = 3) AND (length(b) > 1))`; with no
  WHERE, and over an inner join, the priced Hash Join.
- A LEFT JOIN's ON regex match on its nullable side (`e.b ~ 'v'`) is
  priced as that side's scan filter, a Hash Right Join as on PostgreSQL.
- `... on e.a = e2.a and length(e.b) > 1 where e.b is null` is a Hash Anti
  Join: a call strict in a column proves the ON strict in it
  (`find_nonnullable_vars`), as a bare comparison did.

Fixes RP-1549 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside an expression on its nullable side])

Fixes RP-1866 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join on a coalesce of its nullable side runs it in that side's scan])

Fixes RP-2014 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's on regex over its nullable side is priced])

Fixes RP-2015 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's on call strict in the column its where tests null is an anti join])

Files RP-2010 (a LEFT JOIN's ON conjunct over its preserved side), RP-2011 (an
anti join beside a strict ON operator expression), RP-2012 (an IS NULL
filter beside a non-strict ON expression) and RP-2013 (an inner join's ON
conjunct printed after the WHERE's), each with its gap test.
