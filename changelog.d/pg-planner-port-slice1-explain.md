### The PostgreSQL server's EXPLAIN of a single-table SELECT is the ported planner's plan

The port of PostgreSQL 15's optimizer (`tasks/plan-pg-planner-port.md`,
PR 4) now draws EXPLAIN for the single-table SELECTs it plans. Its quals,
sort keys, alias and VERBOSE lists are printed by the same functions as
the old planner's, from the analysed statement's clauses. Over the
scenarios of `tests/backlog/test_rp_explain_costs.py`, compared whole
with PostgreSQL 15's output, it matches the old planner on every scenario
the old planner got right, and fixes one. `SECANTUS_PG_PLANNER` now
defaults to `auto`; `old` brings back the old planner's EXPLAIN. EXPLAIN
ANALYZE, and the rows a statement returns, are still the old planner's
(PR 5).

#### Changed

- `SECANTUS_PG_PLANNER` unset is `auto`: a non-ANALYZE EXPLAIN of a
  statement the port routes, and draws, prints the port's plan. A
  statement whose analysis found something the drawing does not draw yet
  (an array or expression qual, an InitPlan, a security barrier view, an
  EXPLAIN run inside another, among others) stays with the old planner.

#### Added

- `tools/probes/planner_port_baseline.py --full`: each scenario answered
  by an `auto` server and an `old` one, each answer compared whole with
  PostgreSQL's.

#### Fixed

- An index declared `DESC` is read `Backward` for an ascending ORDER BY,
  and forwards for a descending one, as PostgreSQL reads it (RP-1788, in
  part; `tests/backlog/test_rp_explain_costs.py::test_plan[a desc index
  read for an ascending order is read backward]`). A `min` over it is
  still unpriced.
- A hash index is an Index Scan, never an Index Only Scan: it returns no
  tuples (`amcanreturn` is NULL), which the port's index paths check
  (RP-1837,
  `tests/backlog/test_rp_found_rp1436.py::test_a_hash_index_scan_is_never_index_only`).
