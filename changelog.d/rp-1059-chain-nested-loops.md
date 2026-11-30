### Rust PG server: a three-table join can run as a nested loop over an index, as PostgreSQL's does

When a few rows of one table are looked up in another's index, PostgreSQL
joins them with a nested loop over that index. The Rust PostgreSQL server
did not weigh that plan for three joined tables. It picked a hash or merge
join instead, so `EXPLAIN` showed another plan, and for some queries the
rows came back in another order than PostgreSQL's. It now weighs these
loops when both tables have been analysed: over an index scan, an
index-only scan or a bitmap heap scan, with a `Memoize` or without. In
randomised sweeps of 1,100 joins against PostgreSQL 15.20, matching plans
rose from 829 to 894 and matching row orders from 1,018 to 1,025. Nothing
that matched before stopped matching.

Planning these joins is also faster. The search reads each table's
statistics once for each join key, not again for every join it prices:
three sample joins planned in 15 to 16 ms, down from 39 to 57 ms (debug
builds).

#### Fixed

- A three-table join of analysed tables never ran as a nested loop over
  an index, and `EXPLAIN` drew none of its nested loops. Fixes RP-1059 in
  part (tests/backlog/test_rp_explain_costs.py::test_plan[a range-filtered relation of a three-way join is joined first],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join reads a memoized scan],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join probes an index only scan last],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join probes a bitmap heap scan],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join left joins a probed index],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join rereads a whole table under a probed pair],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join probes a key another class member fixes])
- Such a join could return its rows in another order than PostgreSQL's
  when PostgreSQL runs it as that nested loop. Fixes RP-1059 in part
  (tests/backlog/test_rp_explain_costs.py::test_a_chains_probed_nested_loop_returns_its_rows_in_order)
- `EXPLAIN` of a three-table join drew an index scan of a filtered table
  that was never analysed, where the planner had priced a sequential scan.
  Fixes RP-1059 in part
  (tests/backlog/test_rp_explain_costs.py::test_a_chain_over_never_analysed_tables_draws_its_filtered_scan)
