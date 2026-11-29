### A dropped time-series collection's buckets are cleared by era

The bucket catalog now clears a dropped collection's buckets as mongod's
bucket state registry does: lazily, by era.

#### Fixed

- After a time-series collection is dropped, `serverStatus.bucketCatalog`
  keeps its buckets among the open and managed ones until idle expiry
  reaches them, and `stateManagement` reports the new era
  (`currentEra`), the clears still tracked (`trackedClearOperations`) and
  the eras with buckets left, as mongod 8.2.11 does. Before, the buckets
  were forgotten at once and the era stayed 0.

Fixes RM-799 (tests/backlog/test_rm_bucket_catalog.py::test_dropping_a_collection_clears_its_buckets_by_era)
