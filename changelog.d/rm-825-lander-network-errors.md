### The batch lander no longer reads a GitHub network error as a verdict

One TLS handshake timeout made `scripts/land_batch.sh` report PR #3048 as RED and ask for a bisect, although every check had passed. `scripts/wait_ci.sh` used the same exit code for a failed `gh` call as for a timeout, and the lander reported both as RED. Failed reads are now retried with a back-off, and one that never succeeds has its own exit code and message.

The same gap also worked the other way. When one of the last two `gh` calls, which count the checks and workflow runs that did not pass, failed, its answer could be read as "none". The script could then report GREEN, which the lander merges on. A failed call there is now never read as an answer.

#### Fixed

- `scripts/wait_ci.sh`, `scripts/land_batch.sh`: GitHub reads that need an answer are tried five times (new `scripts/gh_retry.sh`), and polls still failing at the deadline are no longer reported as a timeout. Both scripts exit 5 (`TOOL FAILURE`) when GitHub cannot be read. The lander calls only a failed check or workflow run RED, and exits 3 (`NO VERDICT`) when the wait timed out or the PR conflicts with `main`.
- Fixes RM-825 (`tests/test_wait_ci.py::test_a_gh_call_that_keeps_failing_is_a_tool_failure`, `tests/test_wait_ci.py::test_the_lander_calls_only_a_failed_check_red`).
