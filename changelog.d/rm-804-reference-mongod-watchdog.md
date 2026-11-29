### A reference mongod no longer outlives the test that started it

The test fixtures' reference mongods stopped only in a teardown, so a gate
stopped mid-run, a SIGKILL or a session that ended left them reparented to
PID 1, each holding a port and a store for hours.

#### Fixed

- Every mongod `tests/mongod_reference.py` starts now has a watchdog in its
  own session: when the test process goes first, it stops the mongod and
  removes its dbpath.

Fixes RM-804 (tests/mongod_live/test_reference_mongod_watchdog.py::test_a_killed_owner_takes_its_reference_mongod_with_it)
