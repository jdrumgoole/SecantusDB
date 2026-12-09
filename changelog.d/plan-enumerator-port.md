### `explain` lists the plans mongod's `PlanEnumerator` lists for a contained `$or`

The Rust MongoDB server's candidate plans for an `$or` beside other clauses
are now the ones `mongod` 8.2.11's `PlanEnumerator` produces, not the product
of each branch's indexes. `explain` lists the same eight plans for `{$or:
[{a: 3, b: 1}, {b: 5}], c: {$lt: 3}}` over `a_1`, `b_1`, `a_1_c_1`, `b_1_c_1`
and `c_1_a_1` (it listed eleven), and a `find` with more than one candidate
plan prints `numInterruptChecks` as mongod counts it.

#### Added

- `crates/secantus-commands/src/explain/enumerator.rs`: a port of mongod's
  enumerator memo (the per-index choices, `AND_SORTED` pairs under the
  three-per-`AND` cap, the lockstep `$or` walk capped at ten states), read
  from the 8.2.11 source and checked against the memo mongod logs at query
  verbosity 5.
- `numInterruptChecks` for a `find` over predicates and contained `$or`s
  with several candidate plans: one planning check per index scan of every
  enumerated plan, an intersection mongod then cannot build included.

#### Fixed

- A contained `$or` whose branch can take an outside clause through a
  compound index no longer lists a plan for every combination; intersections
  mongod's access planner cannot build take their turn in the walk and then
  drop out, as there.
- Fixes RM-852 (`tests/backlog/test_rm_found_2026_11_28_rm826.py::test_an_or_of_a_compound_branch_enumerates_mongods_combinations`,
  `tests/mongod_live/test_plan_enumerator.py`). Closes the contained half of
  RM-1102 (`tests/backlog/test_rm_355_364.py::test_a_find_with_two_candidate_plans_counts_its_interrupt_checks`,
  `test_the_checks_of_every_enumerated_plan_are_counted`); a rooted `$or` and
  the shapes the port does not model still print no count. Files RM-1105.
