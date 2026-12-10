### The index-build interrupt-check test no longer races mongod's journal flusher

The RM-1104 comparison of an index build's `numInterruptChecks` held the
journal flusher for a fixed 0.6 s from the operation's start, so a build whose
wait began late, or a flusher that was mid-cycle when the failpoint was set,
made two checks fewer on `mongod` (71 against 73) and failed the test in CI
(runs of 2026-12-10).

#### Fixed

- The test holds the flusher until it is parked (`waitForFailPoint`) and
  releases it 0.3 s after the build's `startIndexBuild` oplog entry is
  written, not on a timer from the operation's start.
- A `createIndexes` that failed under `w: 1` made 25 interrupt checks on its
  command's line where `mongod` makes 20; the 5 more belong to the majority
  write concern's wait, which `w: 1` does not make. The test of that count
  now asks for `w: 1` (the majority wait's count is 24 to 27 as the journal
  flusher's timing decides) and holds 120 of 120 runs on `mongod`.
