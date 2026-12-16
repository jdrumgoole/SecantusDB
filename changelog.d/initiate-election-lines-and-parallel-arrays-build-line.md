### A new set logs its election; a build that meets parallel arrays logs its thread's line

A one-member set's first start now writes, after `ConfigSteady`, the lines mongod 8.2.11 writes as the member takes its config, moves through `STARTUP2`, `RECOVERING` and `SECONDARY` and elects itself (21392, 21393, 21358, the replication threads, the election, the step up to `PRIMARY`). A build in a replica-set member whose scan meets parallel arrays writes its build thread's `Slow query` line with mongod's 23 + k interrupt checks over k good documents first, and the scan's key checks are counted only once the scan ends, as the bulk load makes them.

#### Fixed

- RM-1104 in part (tests/backlog/test_rm_355_364.py::test_a_build_that_meets_parallel_arrays_counts_its_interrupt_checks, ::test_a_scan_that_meets_parallel_arrays_late_counts_a_check_per_good_document).
- RM-305 in part (tests/backlog/test_rm_305_initiate_lines.py::test_initiating_a_set_writes_mongods_state_transition_lines); the `OplogApplier-0` step-up lines stay open.
