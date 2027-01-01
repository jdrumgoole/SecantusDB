### `rawData` and every index kind on a time series' buckets

`rawData: true` on a time-series collection now runs the command on its
buckets, as `mongod` does: reads, writes, index commands, `bulkWrite` and the
command inside `explain`, with the bucket collection's name where `mongod`
gives it in replies, the log and the profile.

Partial, TTL, hidden and collated indexes of a time-series collection are now
kept on its buckets too, with the specification they were created from, so
`mongod` sees and uses them when it opens the store, and the other way round.

#### Added

- `rawData: true` for time-series collections.

#### Fixed

- A partial index on a time-series collection whose filter tested one field
  several ways, or held several `$and`s, was kept with part of its filter
  missing.
- Partial filters that `mongod` refuses on a time-series collection are
  refused, with its message.
- A store holding a time-series index `mongod` had built is no longer refused
  for its `originalSpec`.
- `distinct` reads the index (`DISTINCT_SCAN`) where the index's collation is
  not the query's and the bounds hold no text, and its plan cache key with no
  query, or beside a hidden index, is `mongod`'s.
- The log lines of `update` and `delete` name the kind of collection as
  `mongod` does, a write to `local` takes no lock to wait for a write concern,
  and a `getMore` is profiled with its cursor's `comment`.
