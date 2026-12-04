### EXPLAIN prices null tests, boolean tests, ORs, BETWEEN and COALESCE over expressions

The Rust PostgreSQL server's EXPLAIN printed every cost as zero for a scan,
or a hash join over one, filtered by a null test of an expression
(`length(b) is not null`), a boolean test (`(a > 4) is true`), an OR with
an expression arm, a BETWEEN of an expression in any of its four forms, or
a comparison of a COALESCE. Each is now the clause `clause_selectivity`
estimates as PostgreSQL 15 does, with the plan's rows and costs matching
15.20.

#### Fixed

- A null test of an expression is `nulltestsel`'s default with no
  statistics, the test free; a boolean test of a clause is that clause's
  selectivity (or its complement for IS FALSE / IS NOT TRUE), IS UNKNOWN
  the default; an OR's arms combine `s1 + s2 - s1 * s2`, an arm the
  filter lowers estimated from the table's statistics; BETWEEN, NOT
  BETWEEN and the SYMMETRIC forms are the comparisons
  `transformAExprBetween` makes; COALESCE costs only its arguments and is
  an expression with no statistics.
- An OR over both sides of an inner hash join whose arms each restrict
  one table, its Join Filter, is priced from the arms' restrictions.
- A WHERE conjunct of COALESCE over one table of an inner join is pushed
  to that table's scan, as PostgreSQL's restriction is.
- Fixes RP-1432 (`tests/backlog/test_rp_explain_costs.py::test_plan[a hash join beside a between over an expression is priced]`
  and the five scenarios beside it).
- Fixes RP-1795 (`tests/backlog/test_rp_found_rp1070_expr.py::test_a_coalesce_index_condition_is_priced`):
  a comparison of an indexed `coalesce(t, '')` is an Index Scan priced
  as 15.20's.
- Files RP-1981: an OR over both sides of a hash join beside an IN list,
  another join filter, in a comma join, or above a LEFT join, is still
  unpriced.
