### Rust MongoDB server: a `2dsphere` `$near`'s explain prints its rings' bounds

An executed explain of a `$near` lists the index scan of each ring it
searched, as mongod 8.2.11 does. Over a compound `2dsphere` index, those
scans now print their bounds on the index's other fields too.

#### Fixed

- Each ring's `IXSCAN` lists the bounds the query puts on the index's other
  fields (`t: ["[2, 2]"]`), which were printed as `[MinKey, MaxKey]`. A
  descending field's bounds run from high to low, in a `2d` search's rings
  too. The scans themselves were already bounded.
  Fixes RM-857 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_sphere_near_rings_scan_lists_the_other_fields_bounds).
- A search of one ring lists it as the stage's `inputStage`, not as an
  `inputStages` array of one.
  Fixes RM-1058 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_near_of_one_ring_lists_it_as_its_input_stage).
