### Rust MongoDB server: an `$expr` is run in the plan's order

A filter with an `$expr` is now run in the order `explain` prints it, as
mongod 8.2.11 runs it, where it was run in the order it was written. The
order decides which documents the `$expr` is run on, and so whether one it
fails on fails the command: a `FETCH` runs it before the predicates the
index does not decide, and a collection scan runs it last.

#### Fixed

- `find`, `count`, `distinct`, `aggregate`, updates, deletes and
  `findAndModify` fail where mongod's do (an update of many stops after 160
  documents, where it wrote all 400), and no longer fail on a document
  mongod's plan never runs the `$expr` on.
  Fixes RM-936
  (tests/backlog/test_rm_found_2026_11_30_rm363.py::test_an_expr_is_run_on_documents_another_predicate_leaves_out,
  tests/backlog/test_rm_found_2026_11_30_rm363.py::test_an_expr_is_run_in_the_plans_order_not_the_filters).
