### A restarted set member logs its oplog visibility thread

The Rust MongoDB server, restarted as a replica set's member, now writes
`Oplog visibility thread is starting` (12035900) on `initandlisten` right
after `Initializing all collections in durable catalog`, as mongod 8.2.11 does.

#### Fixed

- Fixes RM-305 (tests/backlog/test_rm_001_028.py::test_a_restart_says_the_oplog_visibility_thread_starts), the restart part; the new-set line on `ReplCoord-0` stays open.
