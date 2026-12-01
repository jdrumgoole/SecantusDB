### A wait for a lock is no longer counted as a yield

The Rust MongoDB server started an operation's yield clock when the command
arrived. mongod 8.2.11 starts it when the plan executor is built, after the
statement has taken its locks. As a result, a delete held up for 0.3 s by
`fsyncLock` reported `numYield: 1` where mongod reports 0. On a slow debug
build, the time spent reaching the executor did the same: a slow deleteMany
reported `numYield: 6` where mongod reports 5. The clock now restarts once
the command's locks, and each delete or update statement's, are granted.

#### Fixed

- A delete's profile entry and log line no longer count a lock wait, or the
  time before its executor runs, as a yield. Fixes RM-609
  (tests/backlog/test_rm_found_rm501.py::test_a_wait_for_a_lock_is_no_yield).
