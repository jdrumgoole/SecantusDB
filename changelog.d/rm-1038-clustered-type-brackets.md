### A clustered `_id` compared to binary, a timestamp or code is a bounded scan

The Rust MongoDB server now bounds a clustered-collection scan by the
type's bracket when the `_id` is compared to binary data, a timestamp or
JavaScript code, as mongod 8.2.11 does, instead of scanning the whole
collection.

#### Fixed

- `{_id: {$gt: BinData(...)}}` and its kin explain as `CLUSTERED_IXSCAN`
  between empty binary and the zero ObjectId; timestamps between (0, 0)
  and (4294967295, 4294967295); code between `Code("")` and
  `Code("", {})`, with the same documents examined as mongod.
  Fixes RM-1038 (tests/backlog/test_rm_found_rm915.py::test_a_comparison_of_any_type_bounds_the_scan)
