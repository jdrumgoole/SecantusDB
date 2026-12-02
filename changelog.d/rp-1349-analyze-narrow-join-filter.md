### EXPLAIN ANALYZE counts the scans of a two-table join whose WHERE filters a side

`secantusd-pg` printed a counted join over bare scans and a bare Hash for
`explain (analyze) select e.b, k.b from e join k on e.a = k.a where k.b =
'v1'`. PostgreSQL 15 prints each scan's actual rows, the Hash's buckets and
memory, and the rows the Filter removed. The join planned on the narrow
two-table path never found its scan's filter, so EXPLAIN ANALYZE gave up on
the rows below it. It now tests each table's rows with the same WHERE
predicates the join runs. That includes a constant the ON carries to the
other side (`where e.a = 5` filters `e` and fixes `k`'s key).

#### Fixed

- EXPLAIN ANALYZE of a narrow-path join prints the actual rows of a
  filtered Seq Scan, its `Rows Removed by Filter`, and the Hash above it.
  This covers a filter on either side or both, a range over a join key, a
  LEFT join's preserved side, and an output alias.

Fixes RP-1349 (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a join whose where filters one side counts its scans], tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a join over an alias whose where filters one side counts its scans])

Files RP-1771 (tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a join whose hashed side is empty reads one outer row]): a hash join whose hashed side is empty still counts nothing below it.
