### Aggregations stay inside their memory budgets

Several aggregations could hold far more memory than their budget allowed.
`$firstN`, `$lastN`, `$maxN`, `$minN`, `$top`, `$topN`, `$bottom` and
`$bottomN` were not counted against the budget each accumulator has;
`$minMaxScaler` never let go of values its window had passed; and a sort of a
time-series collection by time held documents without a limit. Each now keeps
to the same budgets as MongoDB 8.2, spills or refuses at the same point, and
refuses with the same message.

Work that does not fit in memory goes to files in the `_tmp` directory of the
server's own data directory, which only the user running the server can read.
Some of it used to go to the system's temporary directory, readable by other
users of the machine.

The server now keeps every file it creates to its own user, as MongoDB does.
Its data files, and its log, could be read by any user of the machine.

#### Changed

- `secantusd-mdb` sets its umask to `077` as it starts, so new files are
  `0600` and new directories `0700`. `--setParameter honorSystemUmask=true`
  keeps the umask it was started with, and `--setParameter processUmask=027`
  sets another, both as in `mongod`. Files that exist keep their mode, and a
  server embedded in another program leaves that program's umask alone.
- A `$group` with `$first` or `$last` straight behind a `$sort` of a
  time-series collection no longer sorts: it keeps the first or last document
  of each group, as `mongod` does.

#### Fixed

- `$firstN`, `$lastN`, `$maxN`, `$minN`, `$top(N)` and `$bottom(N)` hold to
  `internalQueryTopNAccumulatorBytes` in a `$group`, `$bucketAuto`,
  `$setWindowFields` or expression, and refuse with 146.
- `$minMaxScaler` drops the values its window has passed.
- A `$sort` by the time field of a time-series collection spills over its
  budget, or refuses with 292 when `allowDiskUse` is false, and returns
  documents of equal times in `mongod`'s order.
- Spilled `$group` results of `$stdDevPop` and `$stdDevSamp` merge in
  `mongod`'s order.
- Spill files, those of an index build included, are created private to the
  server's user, under `<dbpath>/_tmp`.
- `--setParameter` given twice for one parameter, with two values, is refused.
- Tests: `tests/mongod_live/test_memory_budgets.py`,
  `tests/mongod_live/test_private_files.py`.
