### A `$centerSphere` over a `2d` index selects what mongod does

The Rust MongoDB server read a `2d` index for `$geoWithin: {$centerSphere}`
over a box reaching only as far in longitude as the radius reaches in
latitude. A cap is wider than it is tall away from the equator
(`asin(sin r / cos lat)`), so documents inside the cap but beyond that box
were never fetched: 208 of 450 random points against mongod 8.2.11's 213.
The covering is now the box of `S2Cap::GetRectBound`, as mongod's `2d`
planner takes it, and a replica-set `deleteMany` through the shape streams
its delete in the plan's paged order like the other geo regions.

#### Fixed

- A `$geoWithin: {$centerSphere}` over a `2d` index no longer misses
  documents inside the cap. Fixes RM-10045
  (tests/backlog/test_rm_found_2026_12_17_center_sphere_2d.py::test_a_center_sphere_over_a_2d_index_selects_what_mongod_selects).
