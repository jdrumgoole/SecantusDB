### A test's `secantusd-mdb` stops when its test process dies

The `rust_mongo_server` fixture, which `tests/backlog` and
`tests/mongod_live` take their servers from, now starts the watchdog the
reference mongods have (RM-804). A test process that was SIGKILLed or
abandoned left its server reparented to launchd, still serving a store a
later pytest run removed. WiredTiger then panicked: 14 of this Mac's 20
`secantusd-mdb` crash reports from 2026-11-24 to 2026-11-29 are of such a
server.

#### Fixed

- Fixes RM-897 in part (`tests/backlog/test_rm_found_2026_11_29_orphaned_server.py::test_a_killed_owner_takes_its_rust_server_with_it`).
  The test files that start the binary themselves are still open.
