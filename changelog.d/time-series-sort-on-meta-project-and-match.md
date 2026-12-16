### A time-series `$sort` on the meta field counts its buckets beside an inclusion `$project` and a `$match` on the meta field

`mongod` 8.2.11 absorbs an inclusion `$project` behind a `$sort` on the meta
field into the unpacking stage, and pushes the part of a `$match` that names
the meta field into the cursor over the buckets. `explain` and the profile now
show what its plan examines for both.

#### Fixed

- `[$sort {m}, $project {v: 1}]` on a time-series collection read all 300
  buckets for a first batch of 101 documents (332 beside a `$set`); it now
  reads the cursor stage's buffers, 96 and then 204 more, as `mongod` does,
  and 51 then 249 beside a `$match` on measurements, which the slot-based
  engine unpacks a bucket at a time. That `$match` printed no count and a `0`
  for its `getMore`.
- `[$sort {m}, $match {v, m}]` printed no count; it now reads the default
  index within the bounds on `m` (50 keys for `m < 50`, 32 under a `$limit` of
  7), as `mongod` does.
- A `$sort` on `m`, a `$match` on measurements, a `$limit` and an inclusion
  `$project` (16 of 300 buckets) is still not read as `mongod` reads it and
  prints no count.
- Fixes part of RM-363
  (`tests/backlog/test_rm_355_364.py::test_a_time_series_sort_on_meta_beside_an_inclusion_project_counts_its_buckets`,
  `test_a_time_series_sort_on_meta_beside_a_match_that_names_the_meta_field_counts_its_buckets`);
  RM-363 stays open for the shape above.
- The two queued-`dbCheck` tests of RM-688 read `local.system.healthlog` the
  moment the run's row left `currentOp`; `mongod` writes a health log record
  through a `DeferredWriter` thread pool of one (`HealthLog::log`, r8.2.11),
  so the record lands a moment later there too. They now wait for it (they
  failed in 4 of 8 runs beside CPU load, and the second only as a cascade of
  the first's early exit on the shared server).
