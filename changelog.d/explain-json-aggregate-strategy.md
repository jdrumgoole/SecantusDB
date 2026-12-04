### Rust PG server: EXPLAIN in JSON, YAML and XML names an aggregate `Aggregate` with its strategy, and a ModifyTable `ModifyTable` with its operation

The structured formats print a node's `sname`, not the text format's name:
every `Agg` node is `"Node Type": "Aggregate"`, followed by its
`"Strategy"` (`Plain`, `Sorted`, `Hashed` or `Mixed`) and `"Partial
Mode"` (`Simple`, or `Partial` / `Finalize`), and every ModifyTable is
`"Node Type": "ModifyTable"` with its `"Operation"` (`Insert`, `Update`,
`Delete`), all before the parent relationship (`ExplainNode`). The Rust
PG server printed `"Node Type": "HashAggregate"` for `explain (costs off,
format json) select b, count(*) from e group by b`, a plain `count(*)`
without its strategy, and `"Node Type": "Insert"` for an INSERT. A
ModifyTable also names its target relation now, as PostgreSQL's
`ExplainModifyTarget` does: `"Relation Name"`, `"Alias"`, and under
VERBOSE `"Schema"`. The text format is unchanged.

Every answer was measured on a private PostgreSQL 15.20 cluster.

#### Fixed

- EXPLAIN (FORMAT JSON / YAML / XML) prints an aggregate as `Aggregate`
  with its `Strategy` and `Partial Mode`.
  Fixes RP-1164 (tests/backlog/test_rp_explain_costs.py::test_plan[a hash aggregate in json is an aggregate of the hashed strategy], tests/backlog/test_rp_explain_costs.py::test_plan[a plain aggregate in json carries its strategy])
- EXPLAIN (FORMAT JSON / YAML / XML) prints an INSERT, UPDATE or DELETE
  as a `ModifyTable` with its `Operation`, `Relation Name` and `Alias`.
  Fixes RP-1989 (tests/backlog/test_rp_explain_costs.py::test_plan[an insert in json is a modify table], tests/backlog/test_rp_explain_costs.py::test_plan[a delete in json is a modify table])

#### Known gaps

- EXPLAIN of an UPDATE or DELETE drops the target's alias, and under
  VERBOSE its scan's `Output`, its schema and its `Filter` (RP-1990).
