### Explain no longer shows plans set aside beside a blocking winner that returned nothing

When the trial's winner sorts in memory and returned no document, mongod
keeps a plan that does not block as a backup and sets no plan aside, so
`allPlansExecution` reports `saveState` 0 on every stage. The Rust MongoDB
server gave the rejected plans' stages 1.

#### Fixed

- Fixes RM-983 (tests/backlog/test_rm_found_rm917.py::test_a_plan_kept_beside_an_empty_sort_is_not_saved)
