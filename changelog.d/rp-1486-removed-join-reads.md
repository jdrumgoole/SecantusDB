### EXPLAIN keeps what a removed join's ON read in its outer relation's scan

A LEFT JOIN that nothing reads, to a table unique on its ON's columns, is
removed from the plan. PostgreSQL leaves the columns its ON read of the outer
side in that relation's target list, so the scan still reads them. The Rust
PostgreSQL server planned the query as if the join had never been written: it
printed an Index Only Scan over an index that does not hold those columns,
where PostgreSQL 15.20 prints an Index Scan, and too small a width on a joined
table's scan and on the Sort or Hash above it. This showed in merge, hash and
nested loop joins, and in single-table scans, with a LIMIT or an aggregate
above them too.

#### Fixed

- `secantus-pgplan`, `secantus-pg`: the planner records what each removed ON
  reads of its outer side, and each scan of those relations reads it too. The
  joins above do not carry it, and a join to a single row leaves nothing.
  Fixes RP-1486 (`tests/backlog/test_rp_explain_costs.py::test_plan[a merge join beside a removed join reads a plain index scan]`,
  and the scenarios beside it).
- Files RP-1540 (a removed join's ON that keeps another join), RP-1541 (a LEFT
  JOIN to a system catalog), RP-1542 (a DISTINCT drawn as a Unique), RP-1543 (a
  GROUP BY over an indexed table), RP-1544 (a backward index scan over a range)
  and RP-1545 (an index range beside an expression filter).
