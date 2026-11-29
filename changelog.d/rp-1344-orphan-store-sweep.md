### The temp sweep no longer deletes a store an orphaned server is still using

A test run that died without stopping its servers left them running,
reparented to launchd, and the next run's sweep of abandoned pytest,
probe and Rust test trees judged the dead run's tree garbage and deleted
it under the server, which died of a WiredTiger panic in its log server or
checkpoint: 23 of 24 `secantusd-pg` and 14 of 20 `secantusd-mdb` crash
reports on one Mac in five days.

#### Fixed

- A sweep (`tests/conftest.py`'s session hooks, `invoke clean`) leaves a
  tree that any running process names on its command line, and sends an
  orphan (parent pid 1) SIGTERM, a clean store shutdown, so a later sweep
  reclaims it. Fixes RP-1344 in part
  (`tests/test_clean_pytest_tmp.py::test_a_dead_run_whose_server_still_runs_is_not_swept`,
  `tests/test_clean_pytest_tmp.py::test_an_orphaned_server_is_stopped_and_its_tree_kept`).
- A `secantusd-pg` the tests start no longer outlives a test process
  killed before its teardown: the harness starts RM-804's watchdog beside
  each one, which stops it and removes a temp store. Fixes RP-1344 in part
  (`tests/test_rust_pgserver_slice.py::test_a_killed_owner_takes_its_server_with_it`).
