### Rust MongoDB server: an index scan decides only what mongod's does

A count of `{a: {$exists: true}}` over a sparse compound index could include
documents without `a`: the index holds a key for a document with any of its
fields, and the server took that key as proof. It now checks the document, as
mongod 8.2.11 does. Three more planning rules now match mongod's.

#### Fixed

- A `$type`, regex or `$mod` predicate over an index that is multikey on any
  of its fields is checked in the FETCH, not on the scan, in an `$or` branch
  and everywhere else. Such a query is no longer planned as covered.
  Fixes RM-909 (tests/backlog/test_rm_found_2026_11_29_rm694.py::test_a_type_in_a_branch_over_a_multikey_index_is_fetched,
  tests/backlog/test_rm_found_2026_12_01_rm909.py::test_an_inexact_predicate_over_a_multikey_index_is_fetched).
- `$type: "object"` and `$type: "date"` are decided by their index bounds.
  Fixes RM-990 (tests/backlog/test_rm_found_2026_12_01_rm909.py::test_an_object_or_date_type_is_decided_by_its_bounds).
- `$exists: true` over a compound sparse index is checked against the
  document, which corrects the count.
  Fixes RM-991 (tests/backlog/test_rm_found_2026_12_01_rm909.py::test_exists_over_a_compound_sparse_index_is_rechecked).
- `COUNT_SCAN` is planned only for one run of keys, and its `startKey` and
  `endKey` show mongod's values after an exclusive end.
  Fixes RM-992 (tests/backlog/test_rm_found_2026_12_01_rm909.py::test_a_count_scan_is_one_run_of_keys).
