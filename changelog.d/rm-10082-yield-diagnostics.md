### The yield-count comparison against mongod prints what moved a count

The `mongod_live` yield-count tests now print, for a failing comparison, each
line's whole yield and lock figures and every other line mongod logged in the
window, so that RM-10082 (mongod counting one yield more than this server on
Linux CI, seen twice) can be told apart: a yield that released the global lock,
a write conflict retried at restore, or a catalog change under a lock-free
reader. The test's expectations are unchanged.

#### Changed

- `tests/mongod_live/test_yield_iterations.py`: diagnostics only (RM-10082).

#### Fixed

- `tests/backlog/test_rm_040_split.py::test_top_lists_the_other_startup_namespaces` (RM-1082)
  asserted mongod's `top` before its query-analysis sampler had listed
  `config.sampledQueriesDiff` (about 0.1 s after the set has a primary), so run
  alone it failed 5 times in 6. It now waits for mongod's own listing, then
  compares exactly.
