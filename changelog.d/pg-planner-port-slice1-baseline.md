### The PostgreSQL server's planner port matches PostgreSQL on 149 single-table EXPLAINs, and the old planner on all of them

The port of PostgreSQL 15's optimizer (`tasks/plan-pg-planner-port.md`) was
compared under `SECANTUS_PG_PLANNER=diff` on the 325 single-table scenarios
of `tests/backlog/test_rp_explain_costs.py`. Of the 151 EXPLAINs it now
plans, 149 draw PostgreSQL 15's plan, one of which the old planner misses.
None is a scenario the old planner gets right and the port gets wrong.
The old planner still plans and runs every statement.

#### Added

- `tools/probes/planner_port_baseline.py`: the comparison, rerunnable on
  any build. It sorts each EXPLAIN into both match, fix, regression, both
  wrong, or left to the old planner and why.

#### Fixed

The port's own plans, which no client sees yet:
- A column the ORDER BY reads and the select list does not is counted in
  the width, as its resjunk entry, even when an `= constant` fixes it.
- An OFFSET with no LIMIT is a Limit node.
- The sort's cost reads the session's `work_mem`.
- A column equal to two different constants gates the scan with a
  `Result`, as the analysis's equivalence class found it.
- An IN list's NULL elements count in its cost.
- The relation is named bare, schema-qualified under VERBOSE, and followed
  by its alias.
- A `security_barrier` view is left to the old planner.
- `diff` records one line per EXPLAIN a client sends, not one more for the
  EXPLAIN the old planner re-enters.

#### Changed

- A table with a partial index is declined by name until the index's
  predicate is proved (`predtest` over the printed quals, with EXPLAIN's
  quals), rather than planned without the index.
