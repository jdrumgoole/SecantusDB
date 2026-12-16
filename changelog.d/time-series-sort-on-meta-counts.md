### A time-series `$sort` on the meta field counts the keys and buckets mongod's plan examines

A `$sort` on the meta field that opens a time-series pipeline is pushed below
the unpacking before a later `$sort` can override it, as `mongod` 8.2.11 does.
`explain` and the profile now show what its plan examines.

#### Fixed

- `[$sort {m}, $match {v}, $sort {v}]` on a time-series collection examined
  300 documents and no keys (224 documents and 76 keys for a second `$sort` on
  `t`, read as a bounded sort); it now examines 300 keys and 300 documents of
  300 buckets, as `mongod` does, whatever the second `$sort` names, in either
  direction, and prints `hasSortStage` when the `$match` passed nothing.
- A bare `$sort` on the meta field (with a `$set`, `$unset` or `$skip` behind
  it) read all 300 buckets for a first batch of 101 documents; it now reads
  the cursor stage's buffers of 32 and 64 (96, then 204 more), as `mongod`
  does.
- Fixes part of RM-363
  (`tests/backlog/test_rm_355_364.py::test_a_time_series_second_sort_behind_a_sort_on_meta_reads_the_index_whole`,
  `test_a_time_series_sort_on_meta_alone_reads_the_buckets_a_buffer_at_a_time`);
  RM-363 stays open for an inclusion `$project` and a `$match` that names the
  meta field.
