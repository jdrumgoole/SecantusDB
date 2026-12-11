### The interrupt-check tests pin the two races mongod loses on a loaded runner

mongod's index build thread writes its slow-query line when it ends, which is after it has answered the command waiting for it, so a log read as the command returns could lack it (CI run 48780468142, attempt 1: `assert answers["mongod"] is not None` for two build shapes). The held-flusher helper now waits for the lines of the builds it started.

On a loaded Linux runner mongod 8.2.12 sometimes made exactly two interrupt checks fewer than this server, in two places, neither of which a macOS box shows. An index build sends its vote for commit readiness to its own node and waits for the answer; when the connection thread that runs the vote signals the commit before the build thread has begun to wait, the wait is skipped (4057 against 4059 for two thousand and one documents, 71 against 73 for a failed build; about one run in thirty under load, measured on a Linux runner with four busy loops). A `w: majority` write waits for its optime to be majority committed unless the journal flusher got there first (15 against 17 for a capped upsert). The helper now parks the vote with `hangBeforeVoteCommitIndexBuild` until the build thread is waiting on it, and the findAndModify test holds the flusher for each write, so on mongod the slower path is the only one.

#### Fixed

- RM-1104 (`tests/backlog/test_rm_355_364.py::test_an_index_build_counts_its_interrupt_checks`, `::test_a_failed_index_build_counts_its_interrupt_checks`) no longer reads the log before the build thread has written its line, and no longer depends on which thread wins the vote.
- RM-1103 (`tests/backlog/test_rm_355_364.py::test_a_find_and_modify_of_a_capped_collection_a_view_or_a_missing_one_counts_its_checks`) no longer depends on whether the flusher beat the write's majority wait.
