### EXPLAIN of a security barrier view read alone is its subquery's priced plan

`secantusd-pg`'s `EXPLAIN` of a SELECT that reads a `security_barrier`
view alone now plans the view as the subquery PostgreSQL keeps it, the
WHERE pushed into it where its operators are leakproof
(`subquery_push_qual`), and draws the Subquery Scan over that plan as
`cost_subqueryscan` prices it, removing it where it only passes the view's
columns through (`trivial_subqueryscan`).

#### Fixed

- `explain select * from kvs` (`kvs` the view `select * from k` marked
  `security_barrier`) printed an unpriced `Subquery Scan on kvs` over `Seq
  Scan on k`; PostgreSQL 15.20 prints `Seq Scan on k  (cost=0.00..15.00
  rows=1000 width=7)`, the trivial scan removed.
- `explain select a from kvs` keeps the Subquery Scan, `(cost=0.00..25.00
  rows=1000 width=4)`, over a scan 36 wide: the column the query does not
  read is a NULL of its type in the subquery's output. A column read only
  by a pushed qual is one too, and the view's table is named apart from
  the view (`Seq Scan on k k_1` under `Subquery Scan on k`).
- `explain select * from kvs where a = 3` pushes the comparison into the
  subquery: `Index Scan using k_pkey on k`, `Index Cond: (a = 3)`. A
  contradiction gates the subquery with a Result at the Subquery Scan's
  cost.
- Fixes RP-1704 (`tests/backlog/test_rp_explain_costs.py::test_plan[a security barrier view read alone is its table]`).

#### Filed

- RP-2042: a qual the view does not push (`~~`) or a column read twice
  is still unpriced.
- RP-2043: a plain view read alone is never pulled up in EXPLAIN.
