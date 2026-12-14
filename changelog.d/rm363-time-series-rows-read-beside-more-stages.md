### A time-series `$match`, `$limit` and `$group` read counts what mongod's does beside more stages

The rows read of a `$match` on measurements and a `$limit` ahead of a
blocking stage (RM-363) now counts the keys and documents examined as
`mongod` 8.2.11 does where it used to decline, or to print 300 buckets.

#### Fixed

- A `$match` on the meta field beside or ahead of the `$match` on
  measurements (read through the default index), two `$match`es or two or
  more `$limit`s (merged as `mongod`'s optimizer merges them), a `$set` or
  `$addFields` between the `$limit` and the `$group`, a `$group` with no
  accumulator behind the `$limit`, and a `$sort` after the `$limit` with a
  `$group` (16 of 300 buckets) or none (32) count their examined keys and
  documents as `mongod` does.
- Fixes part of RM-363 (`tests/backlog/test_rm_355_364.py::test_a_time_series_group_after_a_match_on_measurements_and_a_limit_beside_more_stages`);
  the shapes still declined are the gap test
  `..._beside_stages_still_open`.
