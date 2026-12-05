### An upsert with `$expr` is refused even when a document matches

The Rust MongoDB server refused `$expr` in an upsert's query only when it
went on to insert, so an upsert whose filter matched updated the document.
mongod 8.2 refuses the query before it reads anything.

#### Fixed

- An upsert whose query holds `$expr` (at the top or under `$and`, `$or` or
  `$nor`) fails with 224 `$expr is not allowed in the query predicate for an
  upsert` whether or not a document matches.

Fixes RM-1030 (tests/backlog/test_rm_found_2026_12_01_rm937.py::test_an_upsert_with_an_expr_is_refused_whatever_matches)
