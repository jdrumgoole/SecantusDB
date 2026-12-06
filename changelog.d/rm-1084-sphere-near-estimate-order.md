### A `2dsphere` `$near` searches mongod's rings whatever the other field's values

The Rust MongoDB server's density estimator for a `2dsphere` `$near`
scanned the centre's four neighbour cells in the order S2 lists them, not
in key order as mongod does. A scan that passed one interval then skipped
the entries of an earlier one, so for some values of the index's other
fields (`t: 0`, `t: {$lte: 1}`, `{$in: [0, 2]}` in the probe) the estimate
came out coarser and the search used one or two rings fewer than mongod
8.2.11, with different keys examined and works. The intervals are now
sorted, as the `2d` estimator's already were.

#### Fixed

- Fixes RM-1084 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_sphere_near_with_low_values_of_the_other_field_has_mongods_rings)
