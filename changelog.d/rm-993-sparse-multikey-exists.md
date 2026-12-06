### Rust MongoDB server: `$exists` over a sparse multikey index is decided by the index

A sparse index that is multikey now answers `$exists: true` from its keys
alone, as mongod 8.2.11 does: no FETCH filter, and a `COUNT_SCAN` for a
count. The explain executor's model of a sparse index had keyed a null for
an array element without the path (`[6, 2]` or `{}` under `a.b`), which the
stored index does not hold, so its scans examined keys and documents
mongod's do not.

#### Fixed

- `$exists: true` over a sparse multikey index is exact, and a scan of a
  sparse dotted multikey index examines mongod's keys.
  Fixes RM-993 (tests/backlog/test_rm_found_2026_12_01_rm909.py::test_exists_over_a_multikey_sparse_index_is_exact, tests/backlog/test_rm_found_2026_12_01_rm909.py::test_a_sparse_dotted_multikey_index_holds_mongods_keys)
- `validate`'s `keysPerIndex` no longer counts a null key a sparse index
  does not hold. Fixes RM-1089 (tests/backlog/test_rm_found_2026_12_01_rm909.py::test_validate_counts_a_sparse_indexs_keys)
