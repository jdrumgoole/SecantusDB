### Rust MongoDB server: an `$or` branch holding an object `$elemMatch` is planned and cached as mongod plans it

A branch such as `{d: {$elemMatch: {e: {$lt: 3}}}}` of an `$or` beside
other clauses is now read through an index on a path under the array
(`d.e_1`), as mongod 8.2.11 reads it.

#### Fixed

- The branch was offered no index on `d.e`, so the query fell back to a
  collection scan and left no plan cache entry; with another predicate in
  the branch it tried four plans where mongod tries six. Its scan is now
  an input of its own, first in the `OR`, and its entry carries mongod's
  `estimatedSizeBytes`, including when the `$elemMatch` holds several
  clauses.

Fixes RM-910 (tests/backlog/test_rm_found_2026_11_29_rm694.py::test_an_object_elem_match_or_branch_is_cached, tests/backlog/test_rm_found_2026_11_29_rm694.py::test_an_object_elem_match_or_branch_reports_its_size)
