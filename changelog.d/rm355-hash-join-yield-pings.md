### A `$lookup` that mongod joins by hash counts its yields and interrupt checks

With `internalQueryExecYieldIterations` set, the Rust MongoDB server printed no
`numYields` or `numInterruptChecks` for an aggregate that mongod 8.2.11 runs as
a pushed-down `$lookup`, because it did not know how often the join's stages ask
the yield policy whether to yield. It now counts them as mongod's stages do. The
hash join reads its whole foreign side when the first row is asked for: the
foreign `ScanStage` pings once for each record and for its end, and the
`HashAggStage` that makes each record's key set once for its group and once for
its end, so the join costs `3 * foreign + 1` pings on top of the local rows'. A
`batchSize: 0` command asks for no row and pings nothing; the first `getMore`
that asks reads the foreign side, and the tracker goes on from batch to batch.

#### Fixed

- The yields and interrupt checks of a hash `$lookup`, alone or behind
  `$match`, `$sort`, `$skip` and `$limit` and ahead of a `$match`, match
  mongod's for every batch size and iteration count measured. A `$limit` ahead
  of the join no longer counts a ping for the end it never asks for.
- A join this server does not count (an indexed loop join, a `$group` over the
  join, a nested loop join) still prints none, never a wrong figure. Part (b)
  of RM-355.
