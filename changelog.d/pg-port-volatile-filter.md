### EXPLAIN prices a volatile call in a Filter

A WHERE comparing a volatile built-in's call with a constant
(`random() < 2`) left its Seq Scan printed as all zeros, and its Filter
listed the volatile qual after an equality PostgreSQL regenerates from its
equivalence class. The comparison is now estimated as PostgreSQL does:
an expression with no statistics and no relation, so `DEFAULT_INEQ_SEL`
or `DEFAULT_EQ_SEL` with no range pairing, and with the call's `procost`
charged a row. It also orders in the Filter as `order_qual_clauses` sorts
it. The planner port routes such a WHERE as well.

#### Fixed

- `explain select * from e where random() < 2` prints `cost=0.00..20.00
  rows=333` over 1,000 rows, as PostgreSQL 15.20 does, and `a % 3 = 0 and
  random() < 2` filters by `((random() < '2'::double precision) AND
  ((a % 3) = 0))`. Fixes RP-2113
  (`tests/backlog/test_rp_found_rp1778.py::test_a_volatile_filter_is_priced`,
  `secantus-pgplan` `a_volatile_call_is_an_expression_read_each_row`).
