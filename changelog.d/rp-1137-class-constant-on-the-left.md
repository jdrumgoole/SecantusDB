### Rust PostgreSQL server: EXPLAIN of a constant written on the left of its comparison

EXPLAIN now prints a WHERE comparison written as `3 = e.a` the way
PostgreSQL plans it. Before, a join that such an equality fixed printed
its scan's `Filter` as written, and the inner index scan printed no
`Index Cond`, as though the scan joined every row. An index clause
written as `3 > a` also printed as written.

#### Fixed

- A constant on the left of an equality with a join key now joins the
  key's equivalence class. Its join prints PostgreSQL's Nested Loop:
  every member's equality is rebuilt as `member = constant`
  (`generate_base_implied_equalities_const`), placed after the scan's
  other quals, with `Index Cond: (a = 3)` on the inner index scan. The
  same holds under VERBOSE and for a chain of joins. A LEFT JOIN's outer
  key, fixed as `where 3 = e.a`, is RP-1103's `Nested Loop Left Join`.
  Its clause stays as written (`Filter: (3 = a)`), because the key's
  class has two members.
- An index clause with its constant on the left now prints key first,
  with the operator commuted: `Index Cond: (a < 3)` for `3 > a`. A
  bitmap heap scan's `Recheck Cond` still prints the clause as written,
  as on PostgreSQL 15.
- A scan's `constant = column` is now placed after its other quals, as
  `column = constant` is (`Filter: ((b <> 'x'::text) AND (3 = a))`).

Fixes RP-1137 (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant on the left of its equality is the class's])
