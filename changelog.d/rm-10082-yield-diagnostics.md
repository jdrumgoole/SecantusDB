### The yield-count comparison against mongod prints what moved a count

The `mongod_live` yield-count tests now print, for a failing comparison, each
line's whole yield and lock figures and every other line mongod logged in the
window, so that RM-10082 (mongod counting one yield more than this server on
Linux CI, seen twice) can be told apart: a yield that released the global lock,
a write conflict retried at restore, or a catalog change under a lock-free
reader. The test's expectations are unchanged.

#### Changed

- `tests/mongod_live/test_yield_iterations.py`: diagnostics only (RM-10082).
