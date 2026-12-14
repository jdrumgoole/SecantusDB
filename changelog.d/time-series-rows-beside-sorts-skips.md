### A time-series read behind a `$match` on measurements counts its buckets for more stages, and none of it counts a wrong number

The buckets a time-series `$match` on measurements, a `$limit` and a `$group`
read are counted as `mongod` 8.2.11's slot-based plan reads them for a
`$sort` on the meta field ahead of the `$match`, a `$sort` between the
`$match` and the `$limit`, a `$skip` beside the `$limit`, a `$sort` on the
time field behind the `$limit`, and a `$match` behind the `$limit` that reads
a field a `$set` wrote.

#### Fixed

- `[$sort {m: 1}, $match {v}, $limit 7, $group]` over a time-series
  collection printed 7 buckets examined where `mongod` reads 16 (48 for a
  `$limit` of 70): it is read through the buckets' default index, in order,
  and the rows' buffers (32, then twice as many) fill the `$limit`. A
  `$match` on measurements ahead of a `$sort` on the meta field, and a
  `$sort` on the time field beside a `$match` and a `$limit`, printed the
  `$limit` (7) or every bucket (300) where `mongod` reads 300 and 96; the
  first is now 300, and a read this server does not model (a `$sort` on `m`
  ahead of a `$match` with no `$limit` or `$group`, a `$sort` on `t` beside a
  `$match`) prints no count.
- `$skip` ahead of a `$limit` is swapped behind it as `mongod`'s optimizer
  does (`[$skip 2, $limit 7]` is `[$limit 9, $skip 2]`).
- Fixes part of RM-363
  (`tests/backlog/test_rm_355_364.py::test_a_time_series_group_after_a_match_on_measurements_and_a_limit_beside_stages_of_their_own`,
  `::test_a_time_series_read_it_does_not_model_prints_no_count_rather_than_a_wrong_one`).
  A `$sort` on `t` beside a `$match` on measurements (a bounded sort, 96 of
  300) stays open.
