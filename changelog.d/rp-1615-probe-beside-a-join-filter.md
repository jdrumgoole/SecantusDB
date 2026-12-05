### Rust PG server: a join probing a primary key is priced beside a join filter, on an expression key and under a LIMIT

`EXPLAIN` of a two-table join that PostgreSQL plans as a nested loop into
a primary key, probed by the outer row, printed a hash join with every
cost zero when the ON held another conjunct (`and k.b <> e.b`), when the
key was an expression (`on e.a + 1 = k.a`), when a WHERE tested the
nullable side `IS NULL`, or under a LIMIT. PostgreSQL 15.20 draws the loop
with its costs, and so does this server now, for inner and LEFT joins. A
join filter that reads the probed side moves into the probe as its
`Filter` (`join_clause_is_movable_into`): costed per row the scan fetches
and left out of the loop's own quals, as `cost_index` and
`create_nestloop_path` do, and a Memoize over that probe is keyed on the
filter's outer operands as well as the join key's
(`paraminfo_get_equal_hashops`). Under a LIMIT the merges and nested loops over
the key's index are weighed with their startup costs beside the hash
paths, and the cheapest under the Limit is drawn
(`get_cheapest_fractional_path`), a merge reading both primary keys
presorted included.

#### Fixed

- Fixes RP-1615 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a left join probing the nullable index beside a join filter], tests/backlog/test_rp_explain_costs.py::test_plan[a left join probing the nullable index by an expression], tests/backlog/test_rp_explain_costs.py::test_plan[a left join probing the nullable index under its is null filter], tests/backlog/test_rp_explain_costs.py::test_plan[a left join probing the nullable index under a limit]), with regression scenarios for an inner join's probe beside a join filter, on an expression key and under a LIMIT, a merge join of two primary keys under a LIMIT, and a merge join over a primary key beside a join filter (unpriced before: a Memoize over the probe, keyed on the join column alone, looked cheaper than it is). RP-1615 stays open for a second equality and a Memoize.
- Fixes RP-1997 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a join probing a primary key]): a LIMIT over a join on a key a B-tree leads with is priced, its plan the cheapest under the Limit.
- Files RP-2032 (EXPLAIN ANALYZE of such loops prints no actuals below the join) and RP-2033 (EXPLAIN VERBOSE of one on an expression key prints no Output lists, and under a LIMIT stays an unpriced hash join).
