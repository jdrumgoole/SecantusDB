### `internalQueryExecYieldIterations`: yields counted in a plan executor's work units

The Rust MongoDB server's plan executors yielded by time alone. They now keep
mongod's `PlanYieldPolicy` and `ElapsedTracker` too: `internalQueryExecYieldIterations`
(an int, -1 by default, settable at startup and at runtime, listed by
`getParameter`) makes an executor yield once it has made that many `work()`
calls, as mongod's does, and each yield returns the operation's locks, flow
control ticket and execution ticket and takes them again.

#### Added

- `internalQueryExecYieldIterations`, validated as mongod validates an int
  (a fraction truncated, a bool a one, a string, a long past 32 bits refused
  with `BadValue`). The pings are the works of the plan's root stage, as its
  statistics count them: a scan's documents and one more for its end, a SORT's
  twice that, a limit's results. A `getMore` starts the tracker again. On
  mongod 8.2.11 with 100 iterations, a 1,000-document `update_many`,
  `delete_many` or `find` yields 10 times and admits 12 times, and a write's
  locks and flow control tickets are taken 11 times; so are this server's
  (`tests/mongod_live/test_yield_iterations.py`, 22 comparisons).
- The yield period is compared as mongod's `ElapsedTracker` does: more than
  the period, in whole milliseconds, since the last yield.

#### Fixed

- A read's yield now takes a second execution admission, as mongod's does,
  and a write's flow control ticket is taken again with its locks. Part of
  RM-355; the pipelines mongod runs in SBE, the JournalFlusher's lock grants
  and the index build's two rows stay in the backlog.
