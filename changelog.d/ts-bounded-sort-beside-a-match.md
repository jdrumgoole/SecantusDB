### A time-series sort on time beside a measurement match counts the buckets mongod reads

The Rust MongoDB server printed no `docsExamined` for a time-series
pipeline that sorts on the time field ahead of a `$match` on measurements
with a `$limit` behind it. mongod 8.2.11 moves the `$match` ahead of the sort and
runs `$_internalBoundedSort` over the buckets, the match being the unpacking
stage's own filter ahead of the sorter. The server now reads the buckets the
same way, so the line and the profile entry carry mongod's count (96 of 300
buckets for `[$sort {t: 1}, $match {v: {$lt: 600}}, $limit 7, $group]`).

#### Fixed

- A `$sort` on the time field ahead of a `$match` on measurements counts the
  buckets and documents the bounded sort reads, in `explain`, the log and the
  profile. Part of RM-363
  (tests/backlog/test_rm_355_364.py::test_a_time_series_group_after_a_match_on_measurements_and_a_limit_beside_a_sort_on_time).
