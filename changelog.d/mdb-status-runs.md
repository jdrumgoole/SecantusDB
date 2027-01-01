### A retried time-series insert is remembered across a restart of `secantusd-mdb`

A driver sends a write again when it did not hear the answer. For an insert
into a time-series collection this server kept what it needed to recognise the
retry in memory only, so if it was restarted in between, the retry stored the
measurements a second time. The statements are now written with the
measurements, as on MongoDB 8.2, and the retry stores nothing.

A `$lookup` whose pipeline does not depend on the outer document now runs that
pipeline once rather than once for every outer document. Over 2,000 documents,
a `$group` joined to 200 outer documents took about 90 ms and now takes about
as long as it does for one.

`serverStatus` also reports how commands were run: the read preferences asked
for, the write concerns waited for, sorts, retryable writes, time-series
updates and deletes, API versions by application, and what connections are
doing. A few of MongoDB's numbers are left out rather than shown as zero,
because this server does not keep them: `opWorkingTime`,
`metrics.query.queryFramework`, `metrics.query.planning`,
`metrics.dotsAndDollarsFields`, the operations ended by a client that
disconnected, and the change stream events split for their size. The reads the
server makes for itself, and an explained delete of a time-series collection,
are not counted.

#### Added

- `serverStatus`: `readPreferenceCounters`, `metrics.apiVersions`,
  `metrics.changeStreams.showExpandedEvents`, `metrics.getLastError`,
  `metrics.operation.scanAndOrder`, `metrics.timeseries`,
  `metrics.query.allowDiskUseFalse` and `externalRetryableWriteCount`,
  `transactions.transactionsCollectionWriteCount`, and `connections.active`,
  `threaded`, `exhaustIsMaster`, `exhaustHello`, `awaitingTopologyChanges` and
  `loadBalanced`.

#### Changed

- The leading stages of a `$lookup` pipeline that use no `let` variable and
  make no random choice run once for all the outer documents.

#### Fixed

- A retryable insert into a time-series collection, sent again after a
  restart, stored its measurements twice.
- The reply to a retried time-series insert named `retriedStmtIds`, which
  MongoDB's does not.
- `$sortByCount` and `$bucket` were not reported as sorting: the profiler's
  `hasSortStage` and the counters in `metrics.query.sort` left them out.
- An `update` with a `sort` did not report `hasSortStage` in its profile entry,
  and one of a collection that does not exist had no `planSummary`.
- A sorted `find` or `aggregate` of a collection that does not exist was
  reported as sorting.
- `serverStatus` lists `locks` before `logicalSessionRecordCache`, and the
  numbers of `metrics.query` before its sections, as MongoDB does.
