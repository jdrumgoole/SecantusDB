### Rust PG server: EXPLAIN of an ordered GROUP BY drops the keys a WHERE constant fixes

A GROUP BY key that a WHERE constant fixes, as `b` in `where e.b = 'v1'
group by e.b order by e.b`, has one value in every row. PostgreSQL
therefore neither sorts nor orders by it. Under an ORDER BY of the
group keys, EXPLAIN printed such a grouping as an unpriced Sort over a
HashAggregate. PostgreSQL 15.20 prints `GroupAggregate (cost=0.00..18.10
rows=10 width=11)` straight over the filtered scan, with no Sort, and
EXPLAIN now prints the same.

#### Fixed

- Under an ORDER BY of group keys over one table, the Sort below a
  GroupAggregate leaves out the keys a WHERE constant fixes:
  `Group Key: b, a`, `Sort Key: a`. When the constants fix every group
  key, the GroupAggregate reads the scan directly.
- When the HashAggregate wins, the Sort above it leaves out the fixed
  ORDER BY keys, and it is dropped when the constants fix all of them.
  That plan is weighed as a grouping with no ORDER BY.
- EXPLAIN VERBOSE prints the Output lines of a GroupAggregate whose Sort
  leaves out a fixed key.
- In the ordered comparison, the Sort over the hashed path is costed for
  at least two groups, as `cost_sort` costs it.
- Fixes RP-1165
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a group key a where constant fixes is ordered without a sort]`).

#### Known gaps

- Filed RP-1992: a GROUP BY ordered by an aggregate draws a Subquery
  Scan, unpriced
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a group by ordered by its aggregate is a sort over the aggregate]`).
- Filed RP-1993: a GROUP BY ordered by a key an index leads with is not
  drawn as a GroupAggregate over the index
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a group by ordered by a key an index leads with reads the index]`).
- Filed RP-1994: EXPLAIN ANALYZE of a GROUP BY over one table counts
  nothing below the aggregate
  (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a group by counts the rows below the aggregate]`).
