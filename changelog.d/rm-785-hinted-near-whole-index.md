### A hinted `$near` with no bound on the leading field scans the whole index

Hinted to a compound `2dsphere` index such as `{t: 1, pts: "2dsphere"}`, a
`$near` whose query bounds no field ahead of the geo one (`{z: 3}`, `t` under
`$ne`, or nothing) is planned by mongod 8.2 as a FETCH over a whole-index
IXSCAN, and its documents come back in the index's key order.

#### Fixed

- `secantusd-mdb` returned those documents nearest first, and planned
  GEO_NEAR_2DSPHERE when the leading field had only a negation. It now reads
  them in the index's key order and explains the FETCH, as mongod does.

Fixes RM-785 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_hinted_near_over_an_unbounded_leading_field_scans_the_whole_index)
