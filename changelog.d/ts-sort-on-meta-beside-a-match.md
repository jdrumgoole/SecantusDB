### A time-series sort on the meta field beside a measurement match counts the buckets mongod reads

The Rust MongoDB server printed no `keysExamined` / `docsExamined` for a
time-series pipeline that sorts on the meta field ahead of a `$match` on
measurements with no `$group` behind it, and none for a `$group` with no
`$limit` after such a sort. mongod 8.2.11 pushes the sort into the cursor over
the buckets, through the default index (read backward for a descending sort),
and runs the `$match` as the unpacking stage's own filter. With no `$group` the
classic cursor stage fills buffers of 32, 64, 128 buckets and the stages
behind it pull what they need; a `$group` with no `$limit` reads every bucket.
The server now reads and counts the buckets the same way (32 of 300 for
`[$sort {m: 1}, $match {v: {$lt: 600}}, $limit 7]`, 96 for a `$limit` of 100,
300 for the whole result or the `$group`).

#### Fixed

- A `$sort` on the meta field, either way, ahead of a `$match` on
  measurements counts the buckets and documents it reads, in `explain`, the
  log and the profile. Part of RM-363
  (tests/backlog/test_rm_355_364.py::test_a_time_series_read_beside_a_sort_on_meta_and_a_match_counts_its_buckets).
