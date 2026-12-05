### Rust MongoDB server: an `$or` beside another clause counts its documents twice, as mongod does

A query such as `{$or: [{b: 3, a: 1}, {a: 2, b: 4}], z: null}` runs as a
FETCH above an OR of fetched branches, and mongod 8.2.11 counts each
document at both FETCH stages (`docsExamined` 400 for 200 keys). This server
counted each once, in its profile entry, slow-query line and explain.

#### Fixed

- The FETCH above an OR counts the documents its branches fetched.
  Fixes RM-972 (tests/backlog/test_rm_found_2026_12_01_rm939.py::test_a_contained_or_counts_the_fetch_in_each_branch)
