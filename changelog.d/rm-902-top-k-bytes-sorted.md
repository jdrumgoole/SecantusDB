### Rust MongoDB server: a sort with a limit counts the documents it keeps

A sort that keeps only its first `k` documents counted the bytes of the
first `k` it read, where mongod 8.2.11 counts a document that replaces
another in that one's place. The two differ when the documents' sizes do:
`find().sort({k: -1}).limit(2)` over growing documents counted 167 bytes to
mongod's 3,147. It was wrong for `find` and `aggregate`, in memory and
spilling, wherever a sort's bytes are reported; the documents returned did
not change.

#### Fixed

- A top-k sort's `totalBytesSorted`, `sortTotalDataSizeBytes` and
  `totalDataSizeSorted` are mongod's when the documents differ in size.
  Fixes RM-902
  (`tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_top_k_sort_of_groups_counts_mongods_bytes`,
  `::test_a_top_k_sort_counts_the_documents_it_keeps`).
