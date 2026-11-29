### A `2d` `$near` searches mongod's rings and lists them in its plan

`secantusd-mdb`'s `2d` near search now starts from the ring mongod's
starts from, and its executed explain lists each ring's scan as mongod's
does.

#### Fixed

- The density estimate of a `$near` over a `2d` index read the centre's
  neighbouring cells unsorted, so its scan could skip an entry and begin
  with a ring twice as wide as mongod's (different `searchIntervals`,
  `totalKeysExamined`, and return order among equidistant points). It now
  sorts them, as mongod does.
- An executed explain's `winningPlan` lists the GEO_NEAR stage's
  `inputStages` (each ring's FETCH over IXSCAN, without counts), and a
  `2d` ring's IXSCAN shows the predicates on the index's other fields as
  its `filter`, as mongod 8.2.11 does.

Fixes RM-780 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_near_stage_reports_its_inner_scans_and_counts_their_keys,
tests/backlog/test_rm_geo_wildcard_plans.py::test_an_executed_flat_near_plan_lists_each_rings_scan_as_mongod_does).
Files RM-857.
