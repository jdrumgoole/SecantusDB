### Rust PostgreSQL server: EXPLAIN gates a LEFT join's nested pair by its contradictory ON

In `e left join (k join k k2 on k.a = 3 and k.a = 4) on e.a = k.a`, the
inner join's ON is a set of quals below the outer join. PostgreSQL's
`distribute_qual_to_rels` makes each one-table conjunct a restriction of
that table, and the class `{k.a, 3, 4}` (`ec_below_outer_join`) keeps
`k.a = 3` for `k`'s scan and folds the second constant to a `false` that
gates the scan as a `Result`. `EXPLAIN` here printed both constants as the
pair's `Join Filter`, over a `Seq Scan` of `k`, unpriced.

An inner join on a LEFT join's nullable side whose every ON conjunct reads
one table now runs them in those tables' scans and is a cross join, as
PostgreSQL runs it (the rule that kept such an ON was RP-393's, and wrong).
A pair read through an index for that restriction is priced, and the LEFT
join above it too where its ON fixes the pair's key to a constant, so the
plan takes PostgreSQL's order (a `Hash Right Join` probing with the pair).
A contradictory ON over one table of the pair gates that table's scan.
The rows a query returns do not change. The hash join over such a pair
starts 0.01 early (RP-1956), and a merge reading the constant side in order
is not weighed (RP-1714).

#### Fixed

- `EXPLAIN` of a LEFT join to an inner pair whose ON equates one table's
  column to two constants prints the gated `Result` beneath the pair, in
  PostgreSQL's join order.
  Fixes RP-1596 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's nested pair is gated by its contradictory on]).
- An inner join nested on a LEFT join's nullable side whose ON reads one
  table only reads that table through its index
  (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's nested pair reads its on's constant through an index],
  tests/backlog/test_rp_explain_costs.py::test_plan[a left join's nested pair reads each table's constant through an index]).

#### Filed

- RP-2024: a nested pair's column equality does not carry its ON's
  constant to the other table, nor make the pair dummy when contradicted.
