### Rust MongoDB server: a contained `$or` tries its branch combinations in mongod's lockstep order

mongod 8.2 advances every branch of a contained `$or` together before it
tries other combinations (`internalQueryEnumerationPreferLockstepOrEnumeration`),
so within its cap of ten plans it reaches combinations, such as one
`AND_SORTED` per branch, that the server's odometer order never tried.

#### Fixed

- The planner enumerates `$or` branch combinations in mongod's lockstep
  order, so the plans tried, the winner and the plan cache entry match.
  Fixes RM-899 in part (tests/backlog/test_rm_found_2026_11_29_rm694.py::test_or_branch_combinations_are_tried_in_lockstep)
