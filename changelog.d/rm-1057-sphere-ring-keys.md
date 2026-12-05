### Rust MongoDB server: a `$near`'s ring scans examine mongod's keys

A `2dsphere` `$near` over a compound index now reports the keys and seeks
mongod 8.2 does for each ring's index scan.

#### Fixed

- A ring scan whose earlier fields were all at the end of their last
  interval read one key past them; it now stops there, as mongod does
  (`{pts: {$near: ...}, t: 2}` over `{t: 1, pts: "2dsphere"}`: 20 keys in
  the first ring, not 21).
- A ring of one interval examined the key past its end; mongod's cursor
  stops at an end position and examines none.
- A descending field of the index (`{t: -1, pts: "2dsphere"}`) was scanned
  low to high; it is now scanned in the key pattern's direction.

Fixes RM-1057 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_sphere_near_after_an_equality_examines_mongods_keys)

Filed RM-1084 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_sphere_near_with_low_values_of_the_other_field_has_mongods_rings): with low values of the other field, a `$near` searches one ring fewer than mongod.
