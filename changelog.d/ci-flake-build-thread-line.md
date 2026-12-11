### The index-build tests wait for the build thread's log line

mongod's index build thread writes its slow-query line when it ends, which is after it has answered the command waiting for it, so a log read as the command returns could lack it (CI run 48780468142, attempt 1: `assert answers["mongod"] is not None` for two build shapes). The held-flusher helper now waits for the lines of the builds it started.

#### Fixed

- RM-1104 (`tests/backlog/test_rm_355_364.py::test_an_index_build_counts_its_interrupt_checks`) no longer reads the log before the build thread has written its line.
