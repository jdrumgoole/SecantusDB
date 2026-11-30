### The last test that depended on mongod's time-based yields runs without them

Every `backlog_fixed` and `mongod_live` test file of the Rust MongoDB server that names mongod (275 files, 5,341 tests, not only those that mention `explain`) ran on macOS arm64 against a reference mongod 8.2.11 made to yield at every plan iteration, on a current binary. The tests an earlier sweep could not judge, because they failed on its older binary, now pass; tests for another platform were skipped.

#### Fixed

- RM-391's regression test counts how often a write runs its filter, and a `deleteMany` tests a document again after a yield: with yields forced, mongod itself deleted 263 and 287 of 1,000 documents, under the test's band of 375 to 625. Both servers now run it with time-based yields off; it failed 3 of 3 runs with yields forced before, and passes 3 of 3 since. Two other tests still differ with yields forced, and are right as they are: RM-609's `numYield` test measures the time-based yields themselves, and the `delinquencyInfo` test already turns them off, through a parameter the sweep's setting overrides. Fixes RM-768 (tests/backlog/test_rm_found_2026_11_07d.py::test_a_write_tests_each_document_once).
