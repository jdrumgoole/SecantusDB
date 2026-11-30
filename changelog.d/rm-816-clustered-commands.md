### Rust MongoDB server: count, distinct and the writes read a clustered collection's `_id` as mongod does

`count`, `distinct`, `findAndModify`, updates and deletes on a collection made
with `clusteredIndex` planned `_id` predicates through an `_id_` index such a
collection does not have. Since RM-819 streamed clustered collections, some of
those plans also ran, and read nothing: a `count` or a `delete` of an `_id`
range matched no document, `distinct` of `_id` was empty, `findAndModify`
found nothing, and a `count` or a `distinct` of one `_id` failed with "this
store cannot stream".

#### Fixed

- These commands scan the table between the `_id`s a query names
  (`CLUSTERED_IXSCAN`), as mongod 8.2.11 does, and answer correctly. The scan
  is tried against the indexes the other predicates use. An upsert of one
  `_id`, and a `findAndModify` of one with `fields`, are that scan too.
- The streamed reader never scans a clustered key as an index, and looks one
  `_id` up by the record's key.

Fixes RM-816 (tests/backlog/test_rm_clustered_explain.py::test_the_commands_answer_over_the_ids_of_a_clustered_collection, tests/backlog/test_rm_clustered_explain.py::test_a_count_over_an_id_range_reads_the_clustered_scan, tests/backlog/test_rm_clustered_explain.py::test_a_distinct_over_an_id_range_reads_the_clustered_scan, tests/backlog/test_rm_clustered_explain.py::test_an_update_over_an_id_range_reads_the_clustered_scan, tests/backlog/test_rm_clustered_explain.py::test_a_delete_over_an_id_range_reads_the_clustered_scan).
