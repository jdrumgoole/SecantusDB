### `bucketCatalog` counts open buckets by series, as mongod does

`serverStatus`'s `bucketCatalog.numOpenBuckets` now counts the series that
hold an open bucket, mongod's `openBucketsByKey` size, rather than the open
buckets themselves. A series whose bucket is rolling over keeps both buckets
open, so the count and `numArchivedBuckets` now split as mongod 8.2.11 splits
them. `numIdleBuckets` is read from the stripes' idle lists, not reported equal
to the open count.

#### Fixed

- After a time-backward measurement reopened a stored bucket, mongod reported
  3 open buckets and 2 archived where this server reported 4 and 1.
  Fixes RM-798 (tests/backlog/test_rm_bucket_catalog.py::test_open_and_archived_buckets_split_as_mongod_counts_them)
