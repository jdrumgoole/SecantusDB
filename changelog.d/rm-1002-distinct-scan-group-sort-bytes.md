### Rust MongoDB server: a `$sort` behind a distinct-scan `$group` counts its groups as mongod does

A `$group` mongod answers from a DISTINCT_SCAN builds each group from its
first document with room for every field reserved; a `$sort` behind it now
counts those groups at mongod 8.2.11's size in `totalBytesSorted` and
against its memory budget (213 bytes for an `{_id}` group, where this
server counted 245).

#### Fixed

- Fixes RM-1002 (tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_sort_of_distinct_scan_groups_counts_mongods_bytes)
