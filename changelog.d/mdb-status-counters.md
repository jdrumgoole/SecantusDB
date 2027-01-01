### `secantusd-mdb` counts the stages, operators and index builds it runs

`serverStatus` now reports three more of the things monitoring tools read from
MongoDB: how often each aggregation stage is used
(`metrics.aggStageCounters`), how often each query, expression, accumulator and
window operator is (`metrics.operatorCounters`), and how many index builds ran
and how far each got (`indexBuilds`). The names are those of MongoDB 8.2, and
the same commands move the same numbers by the same amounts.

A few numbers stay lower than MongoDB's, which also counts the stages and
operators it adds itself when it runs `$changeStream`, `$listSessions`,
`$rankFusion`, `$score` and `$scoreFusion`, the operators of a view that a
`$lookup` reads, and an update of a time-series collection.

#### Added

- `serverStatus`: `metrics.aggStageCounters`, `metrics.operatorCounters` and
  `indexBuilds`.

#### Fixed

- `getDefaultRWConcern`'s and `serverStatus`'s `localUpdateWallClockTime` is
  the last time the defaults were read while none are stored, as on MongoDB. It
  was always the time the server started.
