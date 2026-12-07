### Every test's `secantusd-mdb` stops when its test process dies

A killed or abandoned pytest process left the servers its test files had
started themselves running, reparented to launchd, where they panicked once
a later run removed their store. Every test file that starts the binary (or
a reference `mongod`) with `subprocess.Popen` now hands it to
`tests/server_pipes.py::watch_server`, which stops it when its owner dies.

#### Fixed

- Fixes RM-897 (tests/backlog/test_rm_found_2026_11_29_orphaned_server.py::test_every_test_that_starts_a_rust_server_watches_its_owner)
