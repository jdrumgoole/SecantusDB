### A deleted time-series bucket stays in the bucket catalog until its series is written again

On the Rust MongoDB server, a delete or update that writes a time-series
bucket directly now behaves as it does on mongod 8.2. The bucket catalog keeps
the cleared bucket, so it stays in memory, managed and counted, until the next
write to its series releases it. The write also starts a new era in the bucket
state registry.

#### Fixed

- `serverStatus` `bucketCatalog` after a direct write now matches mongod:
  `numBuckets` keeps the cleared bucket, `currentEra` moves on, and a later
  write moves an older bucket into the current era
  (`erasWithRemainingBuckets`). `memoryUsage` now counts the registry's own
  maps: 48 bytes for each era past the first, and 96 for each tracked clear.
  So a dropped collection's figure (14304) and a delete's figure (14152,
  then 14224 and 14176) are now mongod's.

Fixes RM-833 (tests/backlog/test_rm_bucket_catalog.py::test_memory_usage_keeps_cleared_buckets_until_they_are_touched,
tests/backlog/test_rm_bucket_catalog.py::test_direct_write_keeps_its_bucket_counted_in_a_new_era)
