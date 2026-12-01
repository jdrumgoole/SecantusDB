### A three-table join with a comma in its FROM is joined in PostgreSQL's order

The Rust PostgreSQL server now plans `FROM e JOIN k ON e.a = k.a, k k2
WHERE k2.a = e.a AND k2.b = 'v1'` as PostgreSQL does: the WHERE's
equalities are join clauses beside the ONs', and the join order search
weighs them all. The order also decides the order a query with no ORDER BY
returns its rows in, which now follows PostgreSQL's over analysed tables.

#### Fixed

- A three-table FROM list, with or without explicit JOINs in it, ran and
  was drawn in the order the FROM list made. The tables are now searched in
  range table order, whatever order the planner connects the list's items
  in, and a class takes its members from the ONs' clauses, then the
  WHERE's. A CROSS JOIN whose equality is in the WHERE is the same.
- EXPLAIN of such a join with a WHERE on one table printed Hash Joins with
  their equality as a `Join Filter` and no `Hash Cond`.
- A WHERE comparison of two tables' columns (`e.b <> k2.b`) over three
  analysed tables under inner joins kept the search from running. It is now
  the `Join Filter` of the join that first holds both tables, a `<>`
  estimated from the columns' statistics (`neqjoinsel`). Several filters of
  one join print in the order PostgreSQL's join lists them.
- An inner join nested in another (`e JOIN (k JOIN u ON ..) ON ..`) was
  planned as written; PostgreSQL flattens the two into one search.

Fixes RP-1322 (tests/backlog/test_rp_explain_costs.py::test_plan[a join beside a filtered comma item is searched], tests/backlog/test_rp_found_rp1322.py::test_a_comma_joins_rows_come_out_in_the_searched_order)
Fixes RP-1325 (tests/backlog/test_rp_explain_costs.py::test_plan[an inner join nested in another is joined in the cheapest order])

#### Known limitations

- A comma item beside an outer join, a JOIN USING or an ON with more than
  one equality, one joined by two clauses to one table or by none, and a
  filter whose OR compares an analysed column with a constant are still
  planned as written (RP-1671).
- So is a three-way join with a range on an indexed join key, written
  either way (RP-1672).
