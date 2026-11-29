### A hinted `$geoNear` that bounds no leading field fails as mongod fails

An `aggregate` whose leading `$geoNear` is hinted to a compound `2dsphere`
index, with a `query` that bounds none of the fields ahead of the geo one,
is planned by mongod 8.2 as a scan of the whole hinted index rather than a
near search, and fails on the first document that scan returns.

#### Fixed

- `secantusd-mdb` answered the documents. It now fails with 9911902,
  "Query returned a document that is unexpectedly missing the geoNear
  distance: {...}", naming the same first document mongod names.

Fixes RM-786 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_hinted_geo_near_stage_over_an_unbounded_leading_field_fails_in_the_executor)
