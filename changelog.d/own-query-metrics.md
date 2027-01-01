### `secantusd-mdb` tells a query what it cost

`includeQueryStatsMetrics: true` now gives `find`, `aggregate`, `getMore`,
`count` and `distinct` what they counted, as on mongod 8.2: the keys and
documents examined, the bytes read, the time taken, and whether the query
sorted, spilled to disk or ran a plan from the plan cache. The option was
accepted and ignored.

The `numInterruptChecks` of an aggregation can be a few off mongod's, since an
aggregation here does not stop to check at the same places.

#### Added

- `metrics` in the reply of a command sent with
  `includeQueryStatsMetrics: true`.

#### Fixed

- `distinct` on a time-series collection reports what it examined in the
  profiler and the slow-query log.
- `numInterruptChecks` in the slow-query line of a `distinct` on a missing
  collection was one too many.
