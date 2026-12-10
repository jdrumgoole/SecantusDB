### The Rust MongoDB server's `$or` plans follow mongod's access planner more closely

An `$or` beside a clause on one of its branches' fields lists the plans mongod lists: branches that took the clause are separate scans, the `OR`'s children come in the order `sortUsingTags` gives them before identical neighbours collapse, and a collapsed scan keeps its FETCH. An `$or` that collapses to one point scan joins an index scan in an `AND_SORTED`. A randomised comparison of plan lists against mongod 8.2.11 (1,680 shapes) now differs on one.

Planning's `numInterruptChecks` is counted for sorted rooted and contained `$or`s, hinted queries, `min` / `max` and plans the plan cache serves.

#### Fixed

- Fixes RM-1106 in part (tests/backlog/test_rm_plan_enumerator_leftovers.py::test_an_or_of_two_ranges_of_one_field_beside_a_clause_on_it_keeps_mongods_plan_list, `..._branches_that_took_a_clause_beside_the_or_are_not_merged_into_one_scan`, `..._the_or_sorts_its_branches_as_the_access_planner_does_before_collapsing`, `..._a_collapsed_scan_keeps_the_fetch_of_the_scan_it_collapsed_into`); the rest narrowed to an `$or` of equalities.
- Fixes RM-1102 in part (tests/backlog/test_rm_355_364.py::test_a_sorted_or_counts_its_interrupt_checks, `test_the_checks_of_every_enumerated_plan_are_counted`, `test_a_plan_the_cache_serves_counts_its_checks_as_mongods_does`); a hinted rooted `$or`, an object-form `$elemMatch`, hashed, geo, wildcard and collated indexes still print none.
- Files RM-1108: a rooted `$or` under a sort lists plans mongod does not (the randomised comparison with a sort differs on 31 of 630 shapes, 38 before this change).
