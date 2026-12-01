### `explain` refuses a tailable find as the find itself is refused

On the Rust MongoDB server, `explain` of a tailable `find` answered a plan
for a read that `mongod` 8.2.11, and this server's own `find`, refuse.

#### Fixed

- `explain` of a tailable `find` of a collection that is not capped,
  clustered or not, is refused (2) with the query printed, before any plan
  is chosen or hint looked up.
  Fixes RM-823 (tests/backlog/test_rm_clustered_explain.py::test_a_tailable_read_of_an_uncapped_clustered_collection_is_refused).
- The query printed in a refused `explain` includes its `batchSize`.
  Fixes RM-952 (tests/backlog/test_rm_found_rm823.py::test_an_explains_refusal_prints_the_batch_size).
- `explain` of a `find` of a view or a time-series collection refuses the
  options an aggregation does not take (168), such as `tailable`, `min` and
  `returnKey`.
  Fixes RM-953 (tests/backlog/test_rm_found_rm823.py::test_explain_refuses_what_an_aggregation_does_not_take).
- A tailable `$near` or `$nearSphere` `find`, and its `explain`, is refused
  with `Tailable cursors and geo $near cannot be used together` (2).
  Fixes RM-954 (tests/backlog/test_rm_found_rm823.py::test_a_tailable_near_is_refused).
