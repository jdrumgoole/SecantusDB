### The slow-operation lock test waits for the index build's own line

With every operation logged as slow, mongod's index build thread takes the global lock in IS to read its storage statistics for its `Slow query` line, and it can write that line after the `createIndex` command has answered. The test read `serverStatus` as the command returned, so on a loaded runner the build's global IS fell outside the window: CI run 48877108492 read 3 global IS in all five reference runs against this server's 4. Reproduced on Linux mongod 8.2.12 under CPU load (3 of 80 builds read 3, each with the build's line after the command's, and the missing lock 2 to 5 ms later); with the window held open until the build's line is in the log, 0 of 80. `getLog` takes no lock on mongod, logged or not, so the wait adds nothing to the count.

#### Fixed

- RM-299 (`tests/backlog/test_rm_185_locks.py::test_a_slow_operation_takes_the_global_lock_to_log`) measures a `createIndex` until its build thread has written its line.
