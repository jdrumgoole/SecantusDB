### Rust PG server: a join on a call, COALESCE, CASE, NULLIF or GREATEST is a hash or merge join

`EXPLAIN` of a join whose ON equates a built-in call, a COALESCE, a CASE,
a NULLIF or a GREATEST / LEAST over one side with the other side
(`on length(e.b) = e2.a`) now prints the Hash Join or Merge Join
PostgreSQL 15 plans, priced as `cost_qual_eval` charges the key: each
call's `procost` and the coercions its arguments take, nothing for a
COALESCE or a CASE of their own, one operator for a NULLIF or a
GREATEST. A call of a VOLATILE function, or of a user's function, stays
in the join's filter, as `check_hashjoinable` leaves it.

#### Fixed

- A join on a call, a cast of a call or a COALESCE was an unpriced
  Nested Loop. A key that evaluates no operator (`coalesce(e.a, 1)`) is
  no longer taken for a bare column with no statistics.
- A COALESCE, CASE or NULLIF key is not strict, so an `IS NULL` over the
  nullable side of a LEFT join on one no longer makes it an anti join.
- A join on two boolean expressions (`(e.a > 0) = (e2.a > 0)`) now takes
  their two distinct values (`get_variable_numdistinct`): a Hash Join of
  500000 rows, where it was a Merge Join of 5000.
- A merge join's Merge Cond and Sort Key print a call key in parentheses
  (`(upper(e2.b))`), as any computed key.
- Fixes RP-1393 in part (`tests/backlog/test_rp_explain_costs.py::test_plan[a join on a call is a hash join]`,
  `[a join on a cast of a call is a hash join]`, `[a join on a coalesce is a hash join]`,
  `[a join on a call merges on its parenthesised key]`, `[a join on a nullif is a hash join]`);
  a key over two columns of one side, and a LEFT join on a non-strict key
  under an `IS NULL`, stay open.
- Fixes RP-1947 (`tests/backlog/test_rp_explain_costs.py::test_plan[a join on two boolean expressions takes two distinct values]`).
  Files RP-1946: `EXPLAIN` prints a CASE across lines.
