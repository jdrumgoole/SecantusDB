### The SBE explain comparisons no longer depend on how fast a yield period passes

A test-only fix. The `executionStats` comparisons in
`tests/backlog/test_rm_057_084.py` report each stage's `saveState` and
`restoreState`, which an executor moves by yielding after
`internalQueryExecYieldPeriodMS` (10 ms). Under load `mongod` yielded once on
a group over an index where this server, quicker, made none.

#### Fixed

- Both servers run those tests with `internalQueryExecYieldPeriodMS` out of
  reach, as the other comparisons of what an operation takes do.
