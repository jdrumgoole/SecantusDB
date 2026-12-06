### A time-series partial index must translate to the buckets

The Rust MongoDB server refuses, as mongod 8.2 does, a partial index on a
time-series collection whose filter bounds no bucket.

#### Fixed

- `createIndexes` on a time-series collection with a `partialFilterExpression`
  of `$type`, `$exists: false`, `$ne`, `$regex` or an equality with null on a
  measurement now answers code 5916301 ("Error translating non-metadata
  time-series predicate to operate on buckets: ..."), quoting the predicate as
  mongod serializes it. Two were accepted and three refused with code 67.
  Fixes RM-854 (tests/backlog/test_rm_701_time_series_remainder.py::test_a_time_series_partial_index_must_translate_to_the_buckets)
