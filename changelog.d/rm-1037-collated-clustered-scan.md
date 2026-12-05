### A clustered scan under the collection's collation explains as mongod

On a clustered collection with a default collation, the Rust MongoDB
server's `explain` printed a ranged `_id` scan's `minRecord` / `maxRecord`
as the query's strings and replayed the scan in binary order, so
`nReturned` and `totalDocsExamined` were wrong. The RecordIds are the
`_id`s' collation keys, and the ends and the replay now are too.

#### Fixed

- `explain` of a collated clustered `_id` range prints its ends as
  collation keys (the empty string that starts the string bracket as it
  is) and counts the documents mongod 8.2.11 does.
- `explain` of an `EXPRESS_CLUSTERED_IXSCAN` / `EXPRESS_IXSCAN` lookup under
  the index's collation reports `nReturned: 1` where the lookup finds a
  document (it reported 0).

Fixes RM-1037 (tests/backlog/test_rm_found_rm915.py::test_a_matching_collation_bounds_the_scan_by_its_keys)
